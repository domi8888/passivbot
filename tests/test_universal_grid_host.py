import json
from pathlib import Path

import pytest

from live.reconciler import (
    _validate_rust_flat_entry_batch,
    _validate_rust_order_family_for_submitted_strategy,
)
from passivbot_exceptions import FatalBotException
from universal_grid_state import (
    fills_for_side,
    ledger_for,
    load_state,
    save_state,
    seen_trade_ids,
    store_ledgers,
    validate_startup,
)


EXAMPLE = (
    Path(__file__).resolve().parents[1] / "configs" / "examples" / "universal_grid.json"
)


def _example():
    return json.loads(EXAMPLE.read_text())


def test_example_config_passes_startup_checks():
    validate_startup(_example())


def test_startup_rejects_neutral_and_missing_hedge():
    config = _example()
    config["live"]["hedge_mode"] = False
    config["bot"]["long"]["strategy"]["universal_grid"]["direction_mode"] = "neutral"
    config["bot"]["short"]["strategy"]["universal_grid"]["direction_mode"] = "neutral"
    with pytest.raises(ValueError, match="hedge_mode"):
        validate_startup(config)


def test_flat_entry_batch_allows_several_grid_orders():
    _validate_rust_flat_entry_batch(
        ["entry_universal_grid_long", "entry_universal_grid_long"],
        "universal_grid",
        "long",
        "batch",
    )


def test_flat_entry_batch_rejects_martingale_shape_for_this_kind():
    with pytest.raises(FatalBotException):
        _validate_rust_flat_entry_batch(
            ["entry_initial_normal_long"],
            "universal_grid",
            "long",
            "batch",
        )


def test_order_family_accepts_grid_close():
    _validate_rust_order_family_for_submitted_strategy(
        "close_universal_grid_long",
        "universal_grid",
        False,
        False,
        "order",
    )


def test_startup_rejects_min_duration_entry_cooldown():
    # The reconciler judges entry cooldown by effective minutes (including
    # min duration), so a nonzero min_duration must be rejected even when
    # base_duration_minutes is 0.
    config = _example()
    for side in ("long", "short"):
        config["bot"][side]["entry_cooldown"] = {
            "base_duration_minutes": 0,
            "min_duration_minutes": 5,
        }
    with pytest.raises(ValueError, match="entry_cooldown"):
        validate_startup(config)


def test_startup_rejects_adaptive_entry_cooldown_weights():
    config = _example()
    for side in ("long", "short"):
        config["bot"][side]["entry_cooldown"] = {
            "base_duration_minutes": 0,
            "weights_minutes": {"adverse_directionality": 1.0},
        }
    with pytest.raises(ValueError, match="entry_cooldown"):
        validate_startup(config)


def test_instance_lock_rejects_a_second_owner(tmp_path):
    import universal_grid_state as ugs

    path = tmp_path / "universal_grid_state.json"
    ugs.acquire_instance_lock(path)
    held = dict(ugs._LOCK_HANDLES)
    try:
        # Simulate a second process: no cached handle, same state path.
        ugs._LOCK_HANDLES.clear()
        with pytest.raises(ValueError, match="already in use"):
            ugs.acquire_instance_lock(path)
    finally:
        ugs._LOCK_HANDLES.clear()
        ugs._LOCK_HANDLES.update(held)


def test_state_roundtrip_is_atomic_and_keeps_wakeup(tmp_path):
    path = tmp_path / "instance" / "universal_grid_state.json"
    state = {"sides": {}}
    wakeup = store_ledgers(
        state,
        "BTC/USDC:USDC",
        [
            {
                "pside": "long",
                "next_wakeup_ms": 1_700_000_000_000,
                "ledger": {"anchor": 100.0, "seen_trade_ids": ["t1"]},
            }
        ],
    )
    save_state(path, state)
    loaded = load_state(path)
    assert wakeup == 1_700_000_000_000
    assert loaded["sides"]["BTC/USDC:USDC:long"]["anchor"] == 100.0
    assert not list(path.parent.glob("*.tmp")), "the temp file must be renamed away"


class _Fill:
    def __init__(self, trade_id, timestamp, price=100.0, qty=1.0, pside="long", side="buy"):
        self.id = trade_id
        self.timestamp = timestamp
        self.price = price
        self.qty = qty
        self.symbol = "BTC/USDC:USDC"
        self.position_side = pside
        self.side = side
        self.pb_order_type = "entry_universal_grid_long"


def test_fills_before_instance_start_are_not_fed_to_the_grid():
    events = [
        _Fill("history", 1_000),
        _Fill("after-start", 5_000),
    ]
    fills = fills_for_side(
        events,
        symbol="BTC/USDC:USDC",
        pside="long",
        seen=set(),
        started_ms=5_000,
    )
    assert [fill["trade_id"] for fill in fills] == ["after-start"]


def test_neutral_mode_keeps_one_shared_ledger():
    state = {"sides": {}}
    store_ledgers(
        state,
        "BTC/USDC:USDC",
        [
            {"pside": "long", "ledger": {"anchor": 100.0, "seen_trade_ids": ["t1"]}},
            {"pside": "short", "ledger": {"anchor": 100.0, "seen_trade_ids": ["t1"]}},
        ],
        neutral=True,
    )
    assert list(state["sides"]) == ["BTC/USDC:USDC:neutral"]
    for pside in ("long", "short"):
        ledger = ledger_for(state, "BTC/USDC:USDC", pside, neutral=True)
        assert ledger is not None and ledger["anchor"] == 100.0
        assert seen_trade_ids(state, "BTC/USDC:USDC", pside, neutral=True) == {"t1"}


def test_startup_rejects_neutral_with_different_side_params():
    config = _example()
    config["live"]["approved_coins"] = {
        "long": ["BTC/USDC:USDC"],
        "short": ["BTC/USDC:USDC"],
    }
    for side in ("long", "short"):
        config["bot"][side]["strategy"]["universal_grid"]["direction_mode"] = "neutral"
    config["bot"]["short"]["strategy"]["universal_grid"]["spacing_value"] = 99
    with pytest.raises(ValueError, match="identical"):
        validate_startup(config)


def test_startup_rejects_neutral_with_one_side_disabled():
    config = _example()
    config["live"]["approved_coins"] = {"long": ["BTC/USDC:USDC"], "short": []}
    for side in ("long", "short"):
        config["bot"][side]["strategy"]["universal_grid"]["direction_mode"] = "neutral"
    with pytest.raises(ValueError, match="approved_coins.short"):
        validate_startup(config)


def test_startup_rejects_relative_state_path():
    config = _example()
    config["live"]["universal_grid_state_path"] = "state/universal_grid.json"
    with pytest.raises(ValueError, match="absolute"):
        validate_startup(config)


def test_startup_sees_coin_override_re_enabling_hsl():
    config = _example()
    config["coin_overrides"] = {"BTC": {"bot": {"long": {"hsl": {"enabled": True}}}}}
    with pytest.raises(ValueError, match="hsl.enabled"):
        validate_startup(config)


def test_startup_rejects_ledger_from_another_direction_mode(tmp_path):
    # Switching direction_mode is a structural change: the old ledger key is
    # never read again, so it would revive unchanged if the operator switched
    # back. Require a new state path instead of silently reusing it.
    state_path = tmp_path / "universal_grid_state.json"
    save_state(state_path, {"sides": {"BTC:neutral": {"anchor": 100.0}}})
    config = _example()
    config["live"]["universal_grid_state_path"] = str(state_path)
    with pytest.raises(ValueError, match="new state path"):
        validate_startup(config)


def test_startup_rejects_ledger_recorded_with_another_mode(tmp_path):
    state_path = tmp_path / "universal_grid_state.json"
    save_state(
        state_path,
        {
            "sides": {
                "BTC:long": {
                    "anchor": 100.0,
                    "params_fingerprint": "direction_mode=neutral;spacing_value=1",
                }
            }
        },
    )
    config = _example()
    config["live"]["universal_grid_state_path"] = str(state_path)
    with pytest.raises(ValueError, match="direction_mode=neutral"):
        validate_startup(config)


def test_startup_accepts_matching_ledger(tmp_path):
    state_path = tmp_path / "universal_grid_state.json"
    save_state(
        state_path,
        {"sides": {"BTC:long": {"anchor": 100.0, "params_fingerprint": "direction_mode=long"}}},
    )
    config = _example()
    config["live"]["universal_grid_state_path"] = str(state_path)
    validate_startup(config)


def test_backtest_rejects_universal_grid_with_min_cost_filter():
    # The min-cost gate projects "balance x exposure x initial qty pct", but the
    # grid sizes every level itself. Live startup forces the filter off; the
    # backtest must refuse it too instead of deciding on a made-up fraction.
    from backtest import prep_backtest_args

    config = _backtest_ready_config()
    config["backtest"]["filter_by_min_effective_cost"] = True
    with pytest.raises(ValueError, match="filter_by_min_effective_cost"):
        prep_backtest_args(
            config, _BACKTEST_MSS, "binance", is_runtime_compiled=True
        )


def _backtest_ready_config():
    """Template config that passes the isolation rules, for negative tests."""
    from config_utils import get_template_config

    config = get_template_config()
    config["live"]["strategy_kind"] = "universal_grid"
    config["live"]["hedge_mode"] = True
    config["live"]["market_orders_allowed"] = False
    config["live"]["time_in_force"] = "good_till_cancelled"
    config["live"]["max_realized_loss_pct"] = 1.0
    config["backtest"]["coins"] = {"binance": ["BTC/USDT:USDT"]}
    config["backtest"]["filter_by_min_effective_cost"] = False
    # The template is a generic bot config: unstuck, TWEL and the entry cooldown
    # are on by default. A universal_grid backtest has to switch them off, which
    # is exactly what the isolation check enforces.
    for side in ("long", "short"):
        block = config["bot"][side]
        block["hsl"]["enabled"] = False
        block["unstuck"]["enabled"] = False
        block["risk"]["total_exposure_enforcer_enabled"] = False
        block["entry_cooldown"]["base_duration_minutes"] = 0.0
        block["entry_cooldown"]["min_duration_minutes"] = 0.0
        block["entry_cooldown"]["max_duration_minutes"] = 0.0
    return config


_BACKTEST_MSS = {
    "BTC/USDT:USDT": {
        "maker": 0.0001,
        "taker": 0.0005,
        "qty_step": 0.001,
        "price_step": 0.1,
        "min_qty": 0.001,
        "min_cost": 10.0,
        "c_mult": 1.0,
    }
}


def test_backtest_rejects_universal_grid_with_hsl_enabled():
    # HSL filters the grid's orders and appends panic closes, and its fills were
    # being booked as grid take-profits. The backtest must refuse the config
    # instead of producing a result the grid cannot explain.
    from backtest import prep_backtest_args

    config = _backtest_ready_config()
    config["bot"]["long"]["hsl"]["enabled"] = True
    with pytest.raises(ValueError, match="hsl"):
        prep_backtest_args(
            config, _BACKTEST_MSS, "binance", is_runtime_compiled=True
        )


def test_backtest_rejects_universal_grid_with_twel_enabled():
    # The TWEL enforcer has no strategy-kind guard, so it would reduce a grid
    # position in the backtest exactly as it does live.
    from backtest import prep_backtest_args

    config = _backtest_ready_config()
    config["bot"]["long"]["risk"]["total_exposure_enforcer_enabled"] = True
    with pytest.raises(ValueError, match="total_exposure_enforcer"):
        prep_backtest_args(
            config, _BACKTEST_MSS, "binance", is_runtime_compiled=True
        )


def test_backtest_accepts_universal_grid_when_isolation_is_clean():
    # The guard must not fire on a config that follows the rules.
    from backtest import prep_backtest_args

    config = _backtest_ready_config()
    prep_backtest_args(
        config, _BACKTEST_MSS, "binance", is_runtime_compiled=True
    )


def test_backtest_rejects_isolation_breach_on_the_cached_params_path():
    # The isolation rules read the config and the coin list only, so a run that
    # reuses cached params must reject exactly like a fresh one. The check used
    # to sit inside the `backtest_params is None` branch, which meant a warm
    # cache skipped it and HSL/TWEL could rewrite grid orders unnoticed.
    from backtest import prep_backtest_args

    config = _backtest_ready_config()
    _, _, _, cached = prep_backtest_args(
        config, _BACKTEST_MSS, "binance", is_runtime_compiled=True
    )
    config["bot"]["short"]["unstuck"]["enabled"] = True
    with pytest.raises(ValueError, match="unstuck"):
        prep_backtest_args(
            config,
            _BACKTEST_MSS,
            "binance",
            backtest_params=cached,
            is_runtime_compiled=True,
        )


def _grace_bot(value):
    from passivbot import Passivbot

    bot = Passivbot.__new__(Passivbot)
    bot.live_value = lambda _key: value
    return bot


def test_snapshot_grace_ms_from_live_config():
    from passivbot import Passivbot

    assert Passivbot._universal_grid_snapshot_grace_ms(_grace_bot(60.0)) == 60_000
    assert Passivbot._universal_grid_snapshot_grace_ms(_grace_bot(10.5)) == 10_500


def test_snapshot_grace_ms_falls_back_to_kernel_default():
    """A bad knob value must never shrink the unseen-intent window."""
    from passivbot import Passivbot

    for bad in (0, 0.0, -5, float("nan"), float("inf"), "not-a-number", None):
        assert (
            Passivbot._universal_grid_snapshot_grace_ms(_grace_bot(bad)) == 10_000
        ), bad


def test_snapshot_grace_seconds_has_schema_default():
    from config_utils import get_template_config

    config = get_template_config()
    assert config["live"]["universal_grid_snapshot_grace_seconds"] == 10.0


def test_rejected_state_file_stays_rejected_on_later_cycles(tmp_path):
    # The per-process cache may only store a clean verdict. Caching the
    # rejection would make the next startup check in the same process return no
    # problems, and the stale ledger would be re-initialised as a fresh
    # position instead of the instance refusing to start.
    state_path = tmp_path / "universal_grid_state.json"
    save_state(state_path, {"sides": {"BTC:neutral": {"anchor": 100.0}}})
    config = _example()
    config["live"]["universal_grid_state_path"] = str(state_path)
    for _ in range(3):
        with pytest.raises(ValueError, match="new state path"):
            validate_startup(config)



def _bare_bot():
    from passivbot import Passivbot

    return Passivbot.__new__(Passivbot)


def test_expired_mismatch_resets_once_on_first_cycle_after_restart():
    """Downtime counts toward the persisted mismatch window, so a long stop
    would halt on the first cycle after restart. The first-cycle reset
    grants one fresh window; in-window timestamps and halted ledgers are
    untouched, and re-arming an expired timestamp later in the same process
    does not reset again."""
    from passivbot import Passivbot

    now = 1_700_000_100_000
    state = {
        "sides": {
            "old": {"phase": "running", "mismatch_since_ms": now - 3_600_000},
            "fresh": {"phase": "running", "mismatch_since_ms": now - 5_000},
            "halted": {"phase": "halted", "mismatch_since_ms": now - 3_600_000},
            "clean": {"phase": "running", "mismatch_since_ms": 0},
        }
    }
    bot = _bare_bot()
    assert Passivbot._ug_reset_expired_mismatch_once(bot, state, now_ms=now) == 1
    assert state["sides"]["old"]["mismatch_since_ms"] == 0
    assert state["sides"]["fresh"]["mismatch_since_ms"] == now - 5_000
    assert state["sides"]["halted"]["mismatch_since_ms"] == now - 3_600_000

    # Second call in the same process is a no-op even if another ledger's
    # timestamp has since expired.
    state["sides"]["fresh"]["mismatch_since_ms"] = now - 3_600_000
    assert Passivbot._ug_reset_expired_mismatch_once(bot, state, now_ms=now) == 0
    assert state["sides"]["fresh"]["mismatch_since_ms"] == now - 3_600_000
