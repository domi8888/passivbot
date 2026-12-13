# Universal Grid

`live.strategy_kind = "universal_grid"` runs a per-symbol grid with its own ledger:
passive entries, one frozen take-profit per filled lot, entry/TP rate gates, and optional
anchor moves. The Rust kernel lives in `passivbot-rust/src/strategies/universal_grid.rs`;
the Python host only loads the ledger, feeds fills plus the actual open-order snapshot, and
writes the returned ledger back.

The strategy is searchable by the optimizer on both paths: the CPU backends
(`pymoo`/`deap`) evaluate candidates with exact Rust, and the GPU backend screens
single-coin `long`/`short` runs with a Metal proxy kernel before exact validation.
`neutral` mode, multi-coin universes, and `carried_mode=single_tp` stay on the CPU
backends. See [optimizing.md](optimizing.md#optimizing-universal_grid)
for the search-space shaping rules.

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

The backtest entry applies the same min-cost rule: `backtest.filter_by_min_effective_cost`
must be `false` for this kind or `prep_backtest_args` raises. The strategy sizes every level
itself, so the "initial qty pct" projection that filter relies on does not exist and the gate
would otherwise decide on a made-up fraction.

## EMA initial gate (optional)

`ema_gate_mode: "initial"` mirrors trailing_martingale's initial EMA gate: while a
side has nothing filled yet (no lot, nothing carried, no partly filled entry), fresh
entries are only placed once the reference price has reached the EMA band edge —
long at or below `ema_bands.lower * (1 - initial_ema_dist)`, short at or above
`ema_bands.upper * (1 + initial_ema_dist)`, where the bands are the min/max of
`ema_span_0`, `ema_span_1` and their geometric mean span. Once anything has filled
on the side the gate lifts for that deployment; if the side goes flat again it
applies to the next first entry. Already-resting orders are never cancelled by the
gate — it only stops new placements.

Requires `ema_span_0`/`ema_span_1` > 0 and `initial_ema_dist` in `[0, 1]` (a fraction:
`0.01` = 1%). Warmup probes both spans while the gate is on. Only `disabled` and
`initial` are supported for this kind; `all`/`reentry` are rejected.

## Changing parameters under a live ledger

The ledger stores a fingerprint of the parameters that define the grid. Editing any of them
under a running instance halts the ledger (`halt_reason` starts with `params_changed` and
names the fields) instead of half-applying the new config:

| Edited | Effect |
| --- | --- |
| `direction_mode` | **Rejected at startup.** Switching mode needs a new `universal_grid_state_path`; the old ledger key is never read again, so it would otherwise revive unchanged when you switch back. |
| `anchor_mode`, `manual_anchor_price`, `spacing_type`, `spacing_value` | Halt. Anchor and spacing are frozen when the ledger is created, so the new value would silently do nothing. |
| `levels_down`, `levels_up`, `qty_rule`, `qty_value`, `qty_multiplier`, `tp_grids`, `max_active_tp`, `max_active_entries` | Halt. These take effect immediately, which would mix two grid definitions inside one position. |
| `move_mode`, `move_trigger_grids`, stop / take-profit triggers, `carried_*`, `fee_rate` | Halt. |
| `cooldown_seconds`, `tp_cooldown_seconds`, `reject_backoff_seconds` | **Safe to edit in place.** They only throttle placement. |
| `ema_gate_mode`, `ema_span_0`, `ema_span_1`, `initial_ema_dist` | Halt **only while the gate is on** (either before or after the edit). While disabled these fields are inert and not fingerprinted, so toggling values under a disabled gate does nothing. |

Recovery is the same as any other halt: reconcile the position, stop the instance, start a
new one (carried positions go through `carried_mode`). Do not edit the state file.

## Take-profit replacement

`max_active_tp` caps how many take-profits rest at once, so when a nearer lot appears the far
order has to be displaced. The kernel follows the spec's place-then-cancel order: the incoming
take-profit goes out first, and the displaced one is cancelled only after the snapshot confirms
the replacement is resting (`seen`). Until then the displaced order stays in the ideal set, so
the position is never left without protection. The cost is a brief `max_active_tp + 1` resting
count, which the spec allows.

A lot that is merely waiting for the take-profit gate (`tp_cooldown_seconds`) is a different
case: it stays unprotected until the gate opens, and `next_wakeup_ms` schedules a wakeup at
that instant. That is the documented placement-rate behaviour, not a replacement.

## Entry replacement

Entries use the same wait-for-confirmation rule, but for the opposite reason: an extra resting
entry is extra exposure, not extra protection. A cancelled entry keeps its slot until the
snapshot stops showing it, and a side starts at most one replacement per step. Without that,
a single step that opened several nearer levels at once would mark every far order for
cancellation and place all the replacements immediately — the exchange would briefly hold more
than `max_active_entries` orders. The wait costs one cycle per replacement.

## Units

- `spacing_value` is a price (`fixed_price`) or a fraction of the anchor (`fixed_pct`).
- `qty_value` is a quantity, a notional, or an equity fraction, depending on `qty_rule`.
- `take_profit_pct`, `stop_loss_pct`, `fee_rate` are **fractions**: `0.05` means 5%.
  `0` disables the trigger. Startup validation rejects anything above `1`, so a config that
  says `5` (meaning 5%) fails loudly instead of silently asking for a 500% move.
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

`configs/examples/universal_grid.json` carries the full parameter set plus a `_notes` array
with the checklist and the unit reminders (JSON has no comments). It is a **fragment**, not a
runnable config: start from the default template and replace the `live` / `bot` keys shown
there. Both sides carry the same `universal_grid` block; in `neutral` mode the two blocks must
be **identical** and both sides must list the symbol.

## Neutral mode

Both per-side calls read and write **one shared ledger** (`<symbol>:neutral`). The kernel
sorts fills and the open-order snapshot into a canonical order, so the long and short calls
are pure functions of the same input and return the same ledger. Do not run neutral with one
side disabled or in a mode that bypasses the kernel (`panic`/`manual`): the ledger stops
advancing for that side.

## State, halted, and recovery

The ledger is written atomically after every planning cycle. `phase` is one of `running`,
`halted`, `closing`, `stopped`.

The live loop takes an exclusive lock on `<state_path>.lock` for the life of the process, so
a second bot pointed at the same state path fails at startup instead of silently overwriting
the ledger. Give every instance its own state path. The lock is released by the OS on exit,
so a crash never leaves it stuck.

- `halted` is terminal until an operator intervenes. The reason is written to
  `halt_reason` and logged once by the live loop (`[universal_grid] ... halted: ...`).
  Common reasons: `position_mismatch` (fills or positions the ledger cannot attribute),
  `stopped_with_position` (a fill landed after the instance stopped), `params_changed`
  (the config was edited under a live ledger), or a grid-line validation failure from a move.
- A halted ledger **keeps managing existing take-profits** and still honors `close_all`
  exit triggers (timeout / stop-loss / PnL), but never opens or moves again.
- Recovery: inspect the reason, reconcile the position manually, then stop the instance and
  start a **new instance** with corrected parameters. Carried positions go through
  `carried_mode` on the new instance. Editing the state file in place is not supported.

### Manual trades and other bots on the same symbol

The ledger attributes every fill it is fed. A manual trade, or a second bot, on the same
symbol and account is indistinguishable from the grid's own fills, so it will land as an
unattributable quantity and halt the ledger. Either keep the symbol exclusive to this
instance or route discretionary trades through another account. `panic` and `manual` modes
bypass the kernel, which leaves the ledger stale; after either one, expect a
`position_mismatch` halt and plan a restart with a new instance rather than resuming.

## Backtest and live differences

The simulator fills every limit order at its own price and in full. Live GTC limits can
trade through their price (recorded at the actual fill price) and can partially fill; the
ledger handles both, but a backtest cannot reproduce them. A partially filled order keeps
its remaining quantity resting in the captured snapshot, but the simulator's full-fill model
means this path is rarely exercised in a backtest. See the spec section 12 in the strategy
lab notes for the full deviation list.
