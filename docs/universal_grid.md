# Universal Grid

`live.strategy_kind = "universal_grid"` runs a per-symbol grid with its own ledger:
passive entries, one frozen take-profit per filled lot, entry/TP rate gates, and optional
anchor moves. The Rust kernel lives in `passivbot-rust/src/strategies/universal_grid.rs`;
the Python host only loads the ledger, feeds fills plus the actual open-order snapshot, and
writes the returned ledger back.

The strategy is **not** supported by the optimizer. `src/optimize.py` rejects this kind on
both the CPU and GPU paths.

## Prerequisites (startup refuses to run without them)

The grid owns every order on its symbol, so the outer bot must not rewrite them:

| Setting | Value | Why |
| --- | --- | --- |
| `live.hedge_mode` | `true` | per-lot take-profits need two-sided positions |
| `live.market_orders_allowed` | `false` | entries and takes are GTC limits |
| `live.time_in_force` | `good_till_cancelled` | resting orders must not expire |
| `live.filter_by_min_effective_cost` | `false` | the kind has no meaningful sizing fraction |
| `live.max_realized_loss_pct` | `>= 1` | otherwise the loss gate blocks the flatten |
| `live.universal_grid_state_path` | absolute path | ledger must survive config re-renders |
| `bot.<side>.hsl.enabled` | `false` | HSL panic bypasses the ledger |
| `bot.<side>.unstuck.enabled` | `false` | unstuck closes are not lot-aware |
| `bot.<side>.risk.total_exposure_enforcer_enabled` | `false` | TWEL closes are not lot-aware |
| `bot.<side>.entry_cooldown.*` | all zero | the outer cooldown would delete the ladder |
| `live.approved_coins` | exactly one symbol | v1 trades one symbol per instance |

`validate_startup` in `src/universal_grid_state.py` checks the list above, including
`coin_overrides` for the approved coin. TWEL **entry** gating may stay enabled as a
portfolio-level backstop; only the TWEL enforcer must be off.

## Units

- `spacing_value` is a price (`fixed_price`) or a fraction of the anchor (`fixed_pct`).
- `qty_value` is a quantity, a notional, or an equity fraction, depending on `qty_rule`.
- `take_profit_pct`, `stop_loss_pct`, `fee_rate` are **fractions**: `0.05` means 5%.
  `0` disables the trigger.
- `cooldown_seconds`, `tp_cooldown_seconds`, `reject_backoff_seconds`, `timeout_seconds`
  are seconds.

## Minimal config

```json
{
  "live": {
    "strategy_kind": "universal_grid",
    "approved_coins": {"long": ["BTC"], "short": []},
    "hedge_mode": true,
    "market_orders_allowed": false,
    "time_in_force": "good_till_cancelled",
    "filter_by_min_effective_cost": false,
    "max_realized_loss_pct": 1,
    "universal_grid_state_path": "/abs/path/instance/universal_grid_state.json"
  },
  "bot": {
    "long": {
      "hsl": {"enabled": false},
      "unstuck": {"enabled": false},
      "entry_cooldown": {"base_duration_minutes": 0},
      "risk": {"total_exposure_enforcer_enabled": false},
      "strategy": {"universal_grid": {"direction_mode": "long", "levels_down": 10, "levels_up": 0}}
    },
    "short": {
      "hsl": {"enabled": false},
      "unstuck": {"enabled": false},
      "entry_cooldown": {"base_duration_minutes": 0},
      "risk": {"total_exposure_enforcer_enabled": false},
      "strategy": {"universal_grid": {"direction_mode": "long", "levels_down": 10, "levels_up": 0}}
    }
  }
}
```

`configs/examples/universal_grid.json` is the complete parameter reference. Both sides carry
the same `universal_grid` block; in `neutral` mode the two blocks must be **identical** and
both sides must list the symbol.

## Neutral mode

Both per-side calls read and write **one shared ledger** (`<symbol>:neutral`). The kernel
sorts fills and the open-order snapshot into a canonical order, so the long and short calls
are pure functions of the same input and return the same ledger. Do not run neutral with one
side disabled or in a mode that bypasses the kernel (`panic`/`manual`): the ledger stops
advancing for that side.

## State, halted, and recovery

The ledger is written atomically after every planning cycle. `phase` is one of `running`,
`halted`, `closing`, `stopped`.

- `halted` is terminal until an operator intervenes. The reason is written to
  `halt_reason` and logged once by the live loop (`[universal_grid] ... halted: ...`).
  Common reasons: `position_mismatch` (fills or positions the ledger cannot attribute),
  `stopped_with_position` (a fill landed after the instance stopped), or a grid-line
  validation failure from a move.
- A halted ledger **keeps managing existing take-profits** and still honors `close_all`
  exit triggers (timeout / stop-loss / PnL), but never opens or moves again.
- Recovery: inspect the reason, reconcile the position manually, then stop the instance and
  start a **new instance** with corrected parameters. Carried positions go through
  `carried_mode` on the new instance. Editing the state file in place is not supported.

## Backtest and live differences

The simulator fills every limit order at its own price and in full. Live GTC limits can
trade through their price (recorded at the actual fill price) and can partially fill; the
ledger handles both, but a backtest cannot reproduce them. See the spec section 12 in the
strategy lab notes for the full deviation list.
