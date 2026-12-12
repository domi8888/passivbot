import json
from pathlib import Path

import pytest

from live.reconciler import (
    _validate_rust_flat_entry_batch,
    _validate_rust_order_family_for_submitted_strategy,
)
from passivbot_exceptions import FatalBotException
from universal_grid_state import load_state, save_state, store_ledgers, validate_startup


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
    assert not path.with_suffix(path.suffix + ".tmp").exists()
