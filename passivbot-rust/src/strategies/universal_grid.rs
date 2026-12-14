//! Per-side grid ledger. Open orders are reconciled from the exchange snapshot
//! each cycle; the ledger keeps lots, gates, and the anchor generation.

use crate::strategies::{EmaGateMode, StrategyRequest, StrategySide};
use crate::types::{EMABands, ExchangeParams, Order, OrderBook, OrderType};
use serde::{Deserialize, Serialize};

const QTY_EPS: f64 = 1e-9;
/// Default window an intent may stay unseen in the open-orders snapshot
/// before the kernel treats it as never accepted. Live hosts raise this via
/// `snapshot_grace_ms` (see `UniversalGridParams`): the host serializes order
/// writes and admits only one create per wave, so a fresh ledger's burst of
/// entry intents takes ~2.5s per order to actually reach the venue. Backtest
/// params never set the field, so backtests keep this default.
const DEFAULT_SNAPSHOT_GRACE_MS: u64 = 10_000;

fn snapshot_grace_ms(params: &UniversalGridParams) -> u64 {
    if params.snapshot_grace_ms == 0 {
        DEFAULT_SNAPSHOT_GRACE_MS
    } else {
        params.snapshot_grace_ms
    }
}

/// Grace for one intent kind. Both kinds get the wide live window: entry
/// intents are placed in bursts the serialized host admits one per wave,
/// and take-profits burst the same way after a restart that keeps lots but
/// loses resting orders (stop cancelled everything, kernel re-places N
/// TPs, host admits ~1 per wave). With only the 10s default for TPs, the
/// tail of that burst expires unseen five rounds running and its lots land
/// in `dead_lots` with no take-profit ever again — far worse than a genuine
/// venue rejection retrying after the wide window instead of after 10s.
fn intent_grace_ms(params: &UniversalGridParams, kind: IntentKind) -> u64 {
    let _ = kind;
    snapshot_grace_ms(params)
}

fn default_snapshot_grace_ms() -> u64 {
    DEFAULT_SNAPSHOT_GRACE_MS
}
/// How long a position/ledger disagreement may persist before the ledger is
/// halted. The host refreshes positions every cycle but settles fills on its
/// own schedule (`live.position_fill_sync.SETTLE_SECONDS`, 5s, up to
/// `MAX_WAIT_SECONDS`, 15s, under continuous position changes), so a fill
/// that lands between refreshes arrives as a disagreement in either
/// direction: a take-profit booked late reads "flat account, lot still
/// open"; an entry booked late reads "position the ledger never saw".
/// Halting on that first reading parks the ledger in `Halted`, which has no
/// transition back to `Running` and survives a restart, so a single
/// well-timed fill would stop the grid for good. The window therefore
/// matches the host's own synchronization bound: within it, the next fills
/// fetch books the fill and the disagreement disappears; a real mismatch
/// (manual venue trade, lost fill) still halts once it expires.
const MISMATCH_GRACE_MS: u64 = 15_000;
/// Idempotency memory is bounded, but eviction must not reopen the door for
/// replay: evicting an id advances `seen_floor_ms` past that fill instant, and
/// anything older than the floor is treated as already applied.
const SEEN_TRADE_CAP: usize = 2_048;
/// Sanity ceiling so a malformed config cannot make grid validation or
/// planning loop for an unbounded number of levels.
const MAX_GRID_LEVELS: f64 = 1_000.0;
/// How many consecutive `!seen && aged` expiries a take-profit may collect
/// before its lot is treated as a dead position. Each expiry is one grace
/// window, so this is roughly a minute of the venue refusing the order.
const TP_REJECT_LIMIT: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectionMode {
    Long,
    Short,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BookSide {
    #[default]
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorMode {
    AutoMid,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpacingType {
    FixedPrice,
    FixedPct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QtyRule {
    FixedQuantity,
    FixedNotional,
    EquityPct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveMode {
    Fixed,
    Follow,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopType {
    None,
    GridsFromAnchor,
    PctFromAnchor,
    AbsolutePrice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarriedMode {
    None,
    Ignore,
    SingleTp,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UniversalGridParams {
    pub direction_mode: DirectionMode,
    pub levels_down: f64,
    pub levels_up: f64,
    pub anchor_mode: AnchorMode,
    pub manual_anchor_price: f64,
    pub spacing_type: SpacingType,
    pub spacing_value: f64,
    pub qty_rule: QtyRule,
    pub qty_value: f64,
    pub qty_multiplier: f64,
    pub tp_grids: f64,
    pub max_active_tp: f64,
    pub tp_cooldown_seconds: f64,
    pub max_active_entries: f64,
    pub cooldown_seconds: f64,
    pub reject_backoff_seconds: f64,
    pub move_mode: MoveMode,
    pub move_trigger_grids: f64,
    pub max_position_qty: f64,
    pub max_notional: f64,
    pub stop_type: StopType,
    pub stop_loss_down_value: f64,
    pub stop_loss_up_value: f64,
    pub take_profit_pct: f64,
    pub stop_loss_pct: f64,
    pub timeout_seconds: f64,
    pub carried_mode: CarriedMode,
    pub carried_tp_price: f64,
    pub fee_rate: f64,
    /// First-entry EMA gate, mirroring trailing_martingale's `initial` mode:
    /// while a side has no lot, nothing carried and nothing filled yet, fresh
    /// entries are only placed once the reference price has reached the EMA
    /// band edge (long: at or below `ema_bands.lower * (1 - dist)`; short:
    /// at or above `ema_bands.upper * (1 + dist)`). The shared enum's own
    /// default is `Initial`, so absence must explicitly mean `Disabled` to
    /// keep configs written before this gate existed working unchanged.
    #[serde(default = "default_ema_gate_disabled")]
    pub ema_gate_mode: EmaGateMode,
    #[serde(default)]
    pub ema_span_0: f64,
    #[serde(default)]
    pub ema_span_1: f64,
    #[serde(default)]
    pub initial_ema_dist: f64,
    /// Host-runtime snapshot grace override, not a strategy parameter: the
    /// live host injects it from `live.universal_grid_snapshot_grace_seconds`
    /// because its serialized, one-admission-per-wave submission pace needs
    /// a wider window than the 10s kernel default for a fresh ledger's entry
    /// burst. It is deliberately absent from the strategy spec, the params
    /// fingerprint, and every backtest/optimizer conversion, so changing it
    /// never changes strategy identity or backtest semantics. Zero (or an
    /// absent field in old JSON) means the kernel default.
    #[serde(default = "default_snapshot_grace_ms")]
    pub snapshot_grace_ms: u64,
}

fn default_ema_gate_disabled() -> EmaGateMode {
    EmaGateMode::Disabled
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GridPhase {
    #[default]
    Running,
    Halted,
    Closing,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentKind {
    Entry,
    Tp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridLot {
    pub id: u64,
    pub qty: f64,
    pub entry_price: f64,
    pub tp_price: f64,
    pub generation: u64,
    pub level: u32,
    #[serde(default)]
    pub book_side: BookSide,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridIntent {
    pub kind: IntentKind,
    pub level: u32,
    pub lot_id: u64,
    pub price: f64,
    pub qty: f64,
    pub filled_qty: f64,
    pub fill_notional: f64,
    pub placed_ms: u64,
    pub generation: u64,
    pub spacing: f64,
    pub cancel_requested: bool,
    pub seen: bool,
    #[serde(default)]
    pub book_side: BookSide,
    #[serde(default)]
    pub carried: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridLedger {
    pub generation: u64,
    pub anchor: f64,
    pub spacing: f64,
    pub started_ms: u64,
    pub equity_snapshot: f64,
    pub realized_pnl: f64,
    pub last_entry_ms: u64,
    pub last_tp_ms: u64,
    pub tp_placed_once: bool,
    pub next_lot_id: u64,
    pub entry_burst: bool,
    pub phase: GridPhase,
    pub halt_reason: String,
    pub ignored_qty: f64,
    pub lots: Vec<GridLot>,
    pub intents: Vec<GridIntent>,
    pub seen_trade_ids: Vec<String>,
    /// Timestamps aligned with `seen_trade_ids` (same index). Older state files
    /// without this field are padded with zeroes on load.
    #[serde(default)]
    pub seen_trade_ms: Vec<u64>,
    /// Fills older than this instant belong to ids that were evicted from the
    /// bounded seen set; they are replays and are ignored.
    #[serde(default)]
    pub seen_floor_ms: u64,
    pub retry_not_before: Vec<(u32, u64)>,
    /// Canonical `key=value;…` record of the geometry/sizing parameters this
    /// ledger was created with. A mismatch means the config was edited under a
    /// live ledger, which the strategy refuses to absorb silently.
    #[serde(default)]
    pub params_fingerprint: String,
    #[serde(default)]
    pub short_last_entry_ms: u64,
    #[serde(default)]
    pub short_last_tp_ms: u64,
    #[serde(default)]
    pub short_tp_placed_once: bool,
    #[serde(default = "default_burst")]
    pub short_entry_burst: bool,
    #[serde(default)]
    pub short_retry_not_before: Vec<(u32, u64)>,
    #[serde(default)]
    pub carried_qty: f64,
    #[serde(default)]
    pub carried_side: BookSide,
    #[serde(default)]
    pub ignored_long_qty: f64,
    #[serde(default)]
    pub ignored_short_qty: f64,
    /// Consecutive expiries of a take-profit intent that never became `seen`,
    /// keyed by lot id. A venue-side rejection (min notional, tick size) keeps
    /// the order from ever resting, so retrying forever only floods the venue
    /// and leaves the lot unprotected anyway.
    #[serde(default)]
    pub tp_reject_strikes: Vec<(u64, u32)>,
    /// Lots whose take-profit was given up on after `TP_REJECT_LIMIT` strikes.
    /// They are treated as dead positions: no more take-profit attempts, and
    /// the host reports them so the operator can step in.
    #[serde(default)]
    pub dead_lots: Vec<u64>,
    /// Consecutive Closing cycles in which this side's venue position read
    /// zero while the ledger still listed lots/carried on it. The phantom drop
    /// only fires after two in a row, so one stale zero snapshot cannot wipe
    /// lots and their resting take-profits.
    #[serde(default)]
    pub flat_streak_long: u32,
    #[serde(default)]
    pub flat_streak_short: u32,
    /// First instant this ledger saw positions disagree with lots + booked
    /// fills, or 0 when the last cycle agreed. Halting waits
    /// `MISMATCH_GRACE_MS` from here so a fill that has not reached the host's
    /// fill cache yet can still land and clear the disagreement.
    #[serde(default)]
    pub mismatch_since_ms: u64,
}

fn default_burst() -> bool {
    true
}

impl Default for GridLedger {
    fn default() -> Self {
        Self {
            generation: 1,
            anchor: 0.0,
            spacing: 0.0,
            started_ms: 0,
            equity_snapshot: 0.0,
            realized_pnl: 0.0,
            last_entry_ms: 0,
            last_tp_ms: 0,
            tp_placed_once: false,
            next_lot_id: 1,
            entry_burst: true,
            phase: GridPhase::Running,
            halt_reason: String::new(),
            ignored_qty: 0.0,
            lots: Vec::new(),
            intents: Vec::new(),
            seen_trade_ids: Vec::new(),
            seen_trade_ms: Vec::new(),
            seen_floor_ms: 0,
            retry_not_before: Vec::new(),
            params_fingerprint: String::new(),
            short_last_entry_ms: 0,
            short_last_tp_ms: 0,
            short_tp_placed_once: false,
            short_entry_burst: true,
            short_retry_not_before: Vec::new(),
            carried_qty: 0.0,
            carried_side: BookSide::Long,
            ignored_long_qty: 0.0,
            ignored_short_qty: 0.0,
            tp_reject_strikes: Vec::new(),
            dead_lots: Vec::new(),
            flat_streak_long: 0,
            flat_streak_short: 0,
            mismatch_since_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridFill {
    pub trade_id: String,
    pub timestamp_ms: u64,
    pub price: f64,
    pub qty: f64,
    pub is_entry: bool,
    #[serde(default)]
    pub book_side: BookSide,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridOpenOrder {
    pub price: f64,
    pub qty: f64,
    pub is_entry: bool,
    #[serde(default)]
    pub book_side: BookSide,
}

#[derive(Debug, Clone)]
pub struct GridUpdate {
    pub ledger: GridLedger,
    pub next_wakeup_ms: Option<u64>,
    pub entries: Vec<Order>,
    pub closes: Vec<Order>,
}

pub fn validate_arithmetic(params: &UniversalGridParams) -> Result<(), String> {
    if params.spacing_value <= 0.0 || !params.spacing_value.is_finite() {
        return Err("spacing_value must be > 0".into());
    }
    if params.qty_value <= 0.0 || !params.qty_value.is_finite() {
        return Err("qty_value must be > 0".into());
    }
    if params.qty_multiplier <= 0.0 || !params.qty_multiplier.is_finite() {
        return Err("qty_multiplier must be > 0".into());
    }
    if params.tp_grids < 1.0 || params.tp_grids.fract() != 0.0 {
        return Err("tp_grids must be an integer >= 1".into());
    }
    if params.max_active_tp < 1.0 || params.max_active_tp.fract() != 0.0 {
        return Err("max_active_tp must be an integer >= 1".into());
    }
    if !params.cooldown_seconds.is_finite()
        || !params.tp_cooldown_seconds.is_finite()
        || params.cooldown_seconds < 0.0
        || params.tp_cooldown_seconds < 0.0
    {
        return Err("cooldowns must be finite and >= 0".into());
    }
    if !params.reject_backoff_seconds.is_finite() || params.reject_backoff_seconds <= 0.0 {
        return Err("reject_backoff_seconds must be finite and > 0".into());
    }
    // Fractions, not percent: `0.05` means 5%. Without this bound a config that
    // says `5` (intending 5%) silently asks for a 500% move, so the trigger
    // never fires and the safety net is not there when it is needed.
    for (name, value) in [
        ("take_profit_pct", params.take_profit_pct),
        ("stop_loss_pct", params.stop_loss_pct),
    ] {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(format!("{name} must be a fraction in [0, 1] (0.05 = 5%)"));
        }
    }
    if params.levels_down > MAX_GRID_LEVELS || params.levels_up > MAX_GRID_LEVELS {
        return Err(format!("grid levels must not exceed {MAX_GRID_LEVELS}"));
    }
    if params.move_trigger_grids < 0.0 || params.move_trigger_grids.fract() != 0.0 {
        return Err("move_trigger_grids must be an integer >= 0".into());
    }
    if params.max_active_entries < 0.0 || params.max_active_entries.fract() != 0.0 {
        return Err("max_active_entries must be an integer >= 0 (0 means the level count)".into());
    }
    match params.direction_mode {
        DirectionMode::Long => {
            if params.levels_down < 1.0 || params.levels_down.fract() != 0.0 {
                return Err("long mode requires integer levels_down >= 1".into());
            }
            if params.levels_up < 0.0 || params.levels_up.fract() != 0.0 {
                return Err("levels_up must be an integer >= 0".into());
            }
        }
        DirectionMode::Short => {
            if params.levels_up < 1.0 || params.levels_up.fract() != 0.0 {
                return Err("short mode requires integer levels_up >= 1".into());
            }
            if params.levels_down < 0.0 || params.levels_down.fract() != 0.0 {
                return Err("levels_down must be an integer >= 0".into());
            }
        }
        DirectionMode::Neutral => {
            if params.levels_down < 1.0 || params.levels_down.fract() != 0.0 {
                return Err("neutral mode requires integer levels_down >= 1".into());
            }
            if params.levels_up < 1.0 || params.levels_up.fract() != 0.0 {
                return Err("neutral mode requires integer levels_up >= 1".into());
            }
        }
    }
    for side in active_sides(params) {
        let levels = f64::from(level_count(params, side));
        if params.max_active_entries > 0.0 && params.max_active_entries > levels {
            return Err("max_active_entries exceeds that side's level count".into());
        }
    }
    if params.carried_mode == CarriedMode::SingleTp
        && !(params.carried_tp_price.is_finite() && params.carried_tp_price > 0.0)
    {
        return Err("single_tp requires carried_tp_price > 0".into());
    }
    if params.anchor_mode == AnchorMode::Manual
        && !(params.manual_anchor_price.is_finite() && params.manual_anchor_price > 0.0)
    {
        return Err("manual_anchor_price must be > 0".into());
    }
    for (name, value) in [
        ("max_position_qty", params.max_position_qty),
        ("max_notional", params.max_notional),
        ("stop_loss_down_value", params.stop_loss_down_value),
        ("stop_loss_up_value", params.stop_loss_up_value),
        ("take_profit_pct", params.take_profit_pct),
        ("stop_loss_pct", params.stop_loss_pct),
        ("timeout_seconds", params.timeout_seconds),
        ("carried_tp_price", params.carried_tp_price),
        ("fee_rate", params.fee_rate),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(format!("{name} must be finite and >= 0 (0 disables it)"));
        }
    }
    match params.ema_gate_mode {
        EmaGateMode::Disabled => {}
        EmaGateMode::Initial => {
            if !(params.ema_span_0.is_finite() && params.ema_span_0 > 0.0)
                || !(params.ema_span_1.is_finite() && params.ema_span_1 > 0.0)
            {
                return Err("initial EMA gate requires ema_span_0 and ema_span_1 > 0".into());
            }
            if !params.initial_ema_dist.is_finite()
                || !(0.0..=1.0).contains(&params.initial_ema_dist)
            {
                return Err("initial_ema_dist must be a fraction in [0, 1] (0.01 = 1%)".into());
            }
        }
        // `all`/`reentry` gate later entries too; a grid's add-on levels are
        // priced by the grid itself, so only the first-entry gate translates.
        other => {
            return Err(format!(
                "universal_grid supports only disabled/initial ema_gate_mode, got {other:?}"
            ));
        }
    }
    Ok(())
}

pub fn validate_lines(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    anchor: f64,
    balance: f64,
) -> Result<f64, String> {
    validate_arithmetic(params)?;
    exchange
        .validate_required()
        .map_err(|err| format!("exchange params: {err}"))?;
    if !(anchor.is_finite() && anchor > 0.0) {
        return Err("anchor must be > 0".into());
    }
    let spacing = spacing_for(params, anchor);
    if spacing <= 0.0 {
        return Err("spacing must be > 0".into());
    }
    for side in active_sides(params) {
        let levels = level_count(params, side);
        let mut previous = f64::NAN;
        for k in 1..=levels {
            let price = level_price(side, anchor, spacing, k, exchange.price_step);
            if !(price.is_finite() && price > 0.0) {
                return Err(format!("{side:?} level {k} price must be > 0"));
            }
            let tp = tp_price(side, price, params.tp_grids, spacing, exchange.price_step);
            if !(tp.is_finite() && tp > 0.0) {
                return Err(format!("{side:?} level {k} take-profit price must be > 0"));
            }
            if previous.is_finite() && (price - previous).abs() <= exchange.price_step * 0.5 {
                return Err(format!("{side:?} levels {k} and {} collapse to the same tick", k - 1));
            }
            let qty = level_qty(params, balance, price, k, exchange);
            if qty + QTY_EPS < exchange.min_qty {
                return Err(format!("{side:?} level {k} qty is below min_qty"));
            }
            let notional = qty * price * exchange.c_mult;
            if exchange.min_cost > 0.0 && notional + 1e-8 < exchange.min_cost {
                return Err(format!("{side:?} level {k} notional is below min_cost"));
            }
            previous = price;
        }
    }
    Ok(spacing)
}

pub fn reject_new_instance(
    params: &UniversalGridParams,
    long_qty: f64,
    short_qty: f64,
) -> Result<(), String> {
    if params.carried_mode != CarriedMode::SingleTp {
        return Ok(());
    }
    let net = long_qty - short_qty;
    match params.direction_mode {
        DirectionMode::Long if net < -QTY_EPS => {
            Err("single_tp long mode rejects a net short position".into())
        }
        DirectionMode::Short if net > QTY_EPS => {
            Err("single_tp short mode rejects a net long position".into())
        }
        _ => Ok(()),
    }
}

/// Canonical record of the parameters that define the grid geometry and sizing.
///
/// Cooldowns are deliberately left out: they only throttle placement, so editing
/// them under a running instance is safe. Everything else changes what the lots
/// and levels mean, and mixing two definitions inside one ledger is exactly the
/// silent drift this fingerprint exists to stop.
fn params_fingerprint(params: &UniversalGridParams) -> String {
    let mut pairs: Vec<(&str, String)> = vec![
        ("direction_mode", format!("{:?}", params.direction_mode)),
        ("levels_down", fmt_num(params.levels_down)),
        ("levels_up", fmt_num(params.levels_up)),
        ("anchor_mode", format!("{:?}", params.anchor_mode)),
        ("manual_anchor_price", fmt_num(params.manual_anchor_price)),
        ("spacing_type", format!("{:?}", params.spacing_type)),
        ("spacing_value", fmt_num(params.spacing_value)),
        ("qty_rule", format!("{:?}", params.qty_rule)),
        ("qty_value", fmt_num(params.qty_value)),
        ("qty_multiplier", fmt_num(params.qty_multiplier)),
        ("tp_grids", fmt_num(params.tp_grids)),
        ("max_active_tp", fmt_num(params.max_active_tp)),
        ("max_active_entries", fmt_num(params.max_active_entries)),
        ("move_mode", format!("{:?}", params.move_mode)),
        ("move_trigger_grids", fmt_num(params.move_trigger_grids)),
        ("max_position_qty", fmt_num(params.max_position_qty)),
        ("max_notional", fmt_num(params.max_notional)),
        ("stop_type", format!("{:?}", params.stop_type)),
        ("stop_loss_down_value", fmt_num(params.stop_loss_down_value)),
        ("stop_loss_up_value", fmt_num(params.stop_loss_up_value)),
        ("take_profit_pct", fmt_num(params.take_profit_pct)),
        ("stop_loss_pct", fmt_num(params.stop_loss_pct)),
        ("timeout_seconds", fmt_num(params.timeout_seconds)),
        ("carried_mode", format!("{:?}", params.carried_mode)),
        ("carried_tp_price", fmt_num(params.carried_tp_price)),
        ("fee_rate", fmt_num(params.fee_rate)),
    ];
    // EMA gate fields only count while the gate is on: adding them when
    // disabled would halt every pre-existing ledger on upgrade for a no-op,
    // and editing them while disabled is equally inert. Turning the gate on
    // (or retuning it) under a live ledger changes the fingerprint and halts,
    // like every other geometry change.
    if params.ema_gate_mode == EmaGateMode::Initial {
        pairs.push(("ema_gate_mode", format!("{:?}", params.ema_gate_mode)));
        pairs.push(("ema_span_0", fmt_num(params.ema_span_0)));
        pairs.push(("ema_span_1", fmt_num(params.ema_span_1)));
        pairs.push(("initial_ema_dist", fmt_num(params.initial_ema_dist)));
    }
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// Stable numeric text so `100.0` and `100` never look like a change.
fn fmt_num(value: f64) -> String {
    if !value.is_finite() {
        return format!("{value}");
    }
    let text = format!("{value:.10}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Field-level diff used for the halt reason, so the operator sees what moved
/// instead of just "parameters changed".
fn changed_params(old: &str, new: &str) -> Vec<String> {
    let parse = |text: &str| -> std::collections::BTreeMap<String, String> {
        text.split(';')
            .filter_map(|item| item.split_once('='))
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    };
    let old = parse(old);
    let new = parse(new);
    let mut changed = Vec::new();
    for (key, value) in &new {
        match old.get(key) {
            Some(previous) if previous == value => {}
            Some(previous) => changed.push(format!("{key} {previous} -> {value}")),
            None => changed.push(format!("{key} <unset> -> {value}")),
        }
    }
    for (key, value) in &old {
        if !new.contains_key(key) {
            changed.push(format!("{key} {value} -> <unset>"));
        }
    }
    changed
}

pub fn step(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    long_qty: f64,
    short_qty: f64,
    now_ms: u64,
    fills: &[GridFill],
    open_orders: &[GridOpenOrder],
    ledger: GridLedger,
    wants_entries: bool,
    wants_closes: bool,
    ema_bands: EMABands,
    call_side: BookSide,
) -> Result<GridUpdate, String> {
    let mut ledger = ledger;
    if ledger.anchor <= 0.0 {
        reject_new_instance(params, long_qty, short_qty)?;
        let anchor = match params.anchor_mode {
            AnchorMode::Manual => params.manual_anchor_price,
            AnchorMode::AutoMid => reference_price(book).ok_or("reference price is missing")?,
        };
        let spacing = validate_lines(params, exchange, anchor, balance)?;
        ledger.anchor = anchor;
        ledger.spacing = spacing;
        ledger.started_ms = now_ms;
        ledger.equity_snapshot = balance;
        ledger.entry_burst = true;
        ledger.short_entry_burst = true;
        ledger.generation = 1;
        init_carried(params, long_qty, short_qty, &mut ledger);
    }
    if ledger.equity_snapshot <= 0.0 {
        ledger.equity_snapshot = balance;
    }

    // A config edit under a live ledger used to half-apply: anchor and spacing
    // stayed frozen while levels/size/tp_grids took effect immediately, so one
    // position could run on two grid definitions. Refuse to absorb that.
    let fingerprint = params_fingerprint(params);
    if ledger.params_fingerprint.is_empty() {
        // First run after the field was introduced: adopt the current config.
        ledger.params_fingerprint = fingerprint;
    } else if ledger.params_fingerprint != fingerprint && ledger.phase == GridPhase::Running {
        ledger.halt_reason = format!(
            "params_changed [{}]",
            changed_params(&ledger.params_fingerprint, &fingerprint).join("; ")
        );
        ledger.phase = GridPhase::Halted;
        for intent in ledger.intents.iter_mut() {
            if intent.kind == IntentKind::Entry {
                intent.cancel_requested = true;
            }
        }
    }

    // Canonical event order: the long and short calls of a neutral ledger see
    // the same fills and snapshot in a different concatenation order, and both
    // must produce the same ledger.
    let mut fills: Vec<GridFill> = fills.to_vec();
    fills.sort_by(|a, b| {
        (a.timestamp_ms, a.trade_id.as_str(), a.price.to_bits())
            .cmp(&(b.timestamp_ms, b.trade_id.as_str(), b.price.to_bits()))
    });
    let mut open_orders: Vec<GridOpenOrder> = open_orders.to_vec();
    open_orders.sort_by(|a, b| {
        (a.price.to_bits(), a.is_entry, a.qty.to_bits(), a.book_side == BookSide::Short)
            .cmp(&(b.price.to_bits(), b.is_entry, b.qty.to_bits(), b.book_side == BookSide::Short))
    });

    apply_fills(params, &mut ledger, &fills, exchange.price_step);
    mark_snapshot(&mut ledger, &open_orders, exchange.price_step);
    finalize_intents(params, &mut ledger, now_ms, exchange.price_step);
    let mismatch_grace = check_position_consistency(
        params,
        &mut ledger,
        long_qty,
        short_qty,
        exchange.qty_step,
        now_ms,
    );

    if matches!(ledger.phase, GridPhase::Running | GridPhase::Halted) {
        if exit_triggered(params, &ledger, book, now_ms) {
            // close_all exits stay reachable from the halted state; otherwise a
            // stuck ledger would keep a live position forever.
            // A fresh Closing episode needs two consecutive zero readings
            // again before any phantom drop (see the Closing branch below).
            // A Halted -> Closing flip within the same episode must keep the
            // running streak, or the check/exit cycle would reset it forever.
            if ledger.phase == GridPhase::Running {
                ledger.flat_streak_long = 0;
                ledger.flat_streak_short = 0;
            }
            ledger.phase = GridPhase::Closing;
            if ledger.halt_reason.is_empty() {
                // Keep the first reason. A mismatch halt that later exits on
                // `close_all` must still tell the operator why it stopped, or
                // the log only ever says "exit".
                ledger.halt_reason = "exit".into();
            }
            for intent in ledger.intents.iter_mut() {
                if intent.kind == IntentKind::Entry {
                    intent.cancel_requested = true;
                }
            }
        } else if ledger.phase == GridPhase::Running && wants_entries && !mismatch_grace.iter().any(|flag| *flag) {
            maybe_move(params, exchange, book, balance, &mut ledger);
        }
    }

    let mut entries = Vec::new();
    let mut closes = Vec::new();
    for side in active_sides(params) {
        // No new entries on a leg whose position disagrees with the ledger
        // this cycle: the grace window exists to let a late fill book, not
        // to trade against an unseen position. Known lots keep their TPs.
        let side_in_grace = mismatch_grace[match side {
            BookSide::Long => 0,
            BookSide::Short => 1,
        }];
        if ledger.phase == GridPhase::Running && wants_entries && !side_in_grace {
            entries.extend(plan_entries(
                params, side, exchange, book, balance, now_ms, &mut ledger, ema_bands,
            ));
        }
        if ledger.phase == GridPhase::Stopped {
            continue;
        } else if ledger.phase == GridPhase::Closing {
            let position_qty = if side == BookSide::Long { long_qty } else { short_qty };
            let residual = ledger.lots.iter().any(|lot| lot.book_side == side)
                || (ledger.carried_side == side && ledger.carried_qty > QTY_EPS);
            let streak = if side == BookSide::Long {
                &mut ledger.flat_streak_long
            } else {
                &mut ledger.flat_streak_short
            };
            if position_qty <= QTY_EPS && residual {
                // The venue holds nothing on this side but the ledger still
                // lists lots or a carried position (the ledger over-counted).
                // Sending orders cannot make progress here, so after two
                // consecutive zero readings drop the phantom entries: Closing
                // can then reach Stopped instead of bouncing between Closing
                // and Halted forever with a residual it can never flatten.
                // Two readings, not one, because a single stale zero snapshot
                // must not wipe lots and their resting take-profits. Only the
                // take-profit intents go with the lots; an entry intent that
                // was already cancelled may still trade before the cancel is
                // confirmed, so `finalize_intents` keeps owning those until
                // they resolve. This cleanup emits no orders, so it runs even
                // when `wants_closes` is false.
                *streak = streak.saturating_add(1);
                if *streak >= 2 {
                    *streak = 0;
                    ledger.lots.retain(|lot| lot.book_side != side);
                    ledger.intents.retain(|intent| {
                        !(intent.book_side == side && intent.kind == IntentKind::Tp)
                    });
                    prune_lot_marks(&mut ledger);
                    if ledger.carried_side == side {
                        ledger.carried_qty = 0.0;
                    }
                }
            } else {
                *streak = 0;
                if wants_closes && position_qty > QTY_EPS {
                    closes.extend(plan_flatten(
                        params, side, book, exchange, &ledger, position_qty,
                    ));
                }
            }
        } else if wants_closes {
            closes.extend(plan_takes(params, side, now_ms, &mut ledger));
        }
    }
    if params.direction_mode == DirectionMode::Neutral {
        entries.retain(|order| order_matches_side(order, call_side));
        closes.retain(|order| order_matches_side(order, call_side));
    }

    if ledger.phase == GridPhase::Closing
        && ledger.lots.iter().all(|lot| lot.qty <= QTY_EPS)
        && ledger.intents.is_empty()
    {
        // Only terminal intents are removed by `finalize_intents`; a cancelled
        // entry may still trade before the cancel is confirmed, so Stopped is
        // reachable only after every intent has been resolved.
        ledger.phase = GridPhase::Stopped;
    }

    let next_wakeup_ms = wakeup_ms(params, &ledger, now_ms);
    Ok(GridUpdate {
        ledger,
        next_wakeup_ms,
        entries,
        closes,
    })
}

pub fn active_for_side(params: &UniversalGridParams, side: StrategySide) -> bool {
    match params.direction_mode {
        DirectionMode::Neutral => true,
        DirectionMode::Long => side == StrategySide::Long,
        DirectionMode::Short => side == StrategySide::Short,
    }
}

fn book_side_of(side: StrategySide) -> BookSide {
    match side {
        StrategySide::Long => BookSide::Long,
        StrategySide::Short => BookSide::Short,
    }
}

fn order_matches_side(order: &Order, side: BookSide) -> bool {
    order.order_type.is_long() == (side == BookSide::Long)
}

pub fn run_request(request: &StrategyRequest<'_>, side: StrategySide) -> Option<GridUpdate> {
    let crate::strategies::StrategyParams::UniversalGrid(params) = request.strategy_params else {
        return None;
    };
    if !active_for_side(params, side) {
        return None;
    }
    let ledger = request.grid_ledger.cloned().unwrap_or_default();
    let (long_qty, short_qty, fills, orders) = match side {
        StrategySide::Long => (
            request.position.size.abs(),
            request.other_position_qty,
            tag_fills(request.grid_fills, BookSide::Long, request.other_fills, BookSide::Short),
            tag_orders(request.grid_open_orders, BookSide::Long, request.other_open_orders, BookSide::Short),
        ),
        StrategySide::Short => (
            request.other_position_qty,
            request.position.size.abs(),
            tag_fills(request.other_fills, BookSide::Long, request.grid_fills, BookSide::Short),
            tag_orders(request.other_open_orders, BookSide::Long, request.grid_open_orders, BookSide::Short),
        ),
    };
    step(
        params,
        request.exchange,
        &request.state.order_book,
        request.state.balance,
        long_qty,
        short_qty,
        request.now_ms,
        &fills,
        &orders,
        ledger,
        request.wants_entries,
        request.wants_closes,
        request.state.ema_bands,
        book_side_of(side),
    )
    .ok()
}

fn tag_fills(left: &[GridFill], left_side: BookSide, right: &[GridFill], right_side: BookSide) -> Vec<GridFill> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    for fill in left {
        let mut copy = fill.clone();
        copy.book_side = left_side;
        out.push(copy);
    }
    for fill in right {
        let mut copy = fill.clone();
        copy.book_side = right_side;
        out.push(copy);
    }
    out
}

fn tag_orders(
    left: &[GridOpenOrder],
    left_side: BookSide,
    right: &[GridOpenOrder],
    right_side: BookSide,
) -> Vec<GridOpenOrder> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    for order in left {
        let mut copy = order.clone();
        copy.book_side = left_side;
        out.push(copy);
    }
    for order in right {
        let mut copy = order.clone();
        copy.book_side = right_side;
        out.push(copy);
    }
    out
}

fn init_carried(params: &UniversalGridParams, long_qty: f64, short_qty: f64, ledger: &mut GridLedger) {
    match params.carried_mode {
        CarriedMode::None => {}
        CarriedMode::Ignore => {
            if params.direction_mode == DirectionMode::Neutral {
                ledger.ignored_long_qty = long_qty;
                ledger.ignored_short_qty = short_qty;
            } else if params.direction_mode == DirectionMode::Long {
                ledger.ignored_qty = long_qty;
            } else {
                ledger.ignored_qty = short_qty;
            }
        }
        CarriedMode::SingleTp => match params.direction_mode {
            DirectionMode::Long => {
                ledger.carried_qty = long_qty;
                ledger.carried_side = BookSide::Long;
            }
            DirectionMode::Short => {
                ledger.carried_qty = short_qty;
                ledger.carried_side = BookSide::Short;
            }
            DirectionMode::Neutral => {
                let net = long_qty - short_qty;
                if net >= 0.0 {
                    ledger.carried_qty = net;
                    ledger.carried_side = BookSide::Long;
                    ledger.ignored_long_qty = short_qty;
                    ledger.ignored_short_qty = short_qty;
                } else {
                    ledger.carried_qty = -net;
                    ledger.carried_side = BookSide::Short;
                    ledger.ignored_long_qty = long_qty;
                    ledger.ignored_short_qty = long_qty;
                }
            }
        },
    }
}

fn active_sides(params: &UniversalGridParams) -> Vec<BookSide> {
    match params.direction_mode {
        DirectionMode::Long => vec![BookSide::Long],
        DirectionMode::Short => vec![BookSide::Short],
        DirectionMode::Neutral => vec![BookSide::Long, BookSide::Short],
    }
}

fn level_count(params: &UniversalGridParams, side: BookSide) -> u32 {
    match side {
        BookSide::Long => params.levels_down as u32,
        BookSide::Short => params.levels_up as u32,
    }
}

fn spacing_for(params: &UniversalGridParams, anchor: f64) -> f64 {
    match params.spacing_type {
        SpacingType::FixedPrice => params.spacing_value,
        SpacingType::FixedPct => anchor * params.spacing_value,
    }
}

fn is_long(side: BookSide) -> bool {
    side == BookSide::Long
}

fn level_price(side: BookSide, anchor: f64, spacing: f64, k: u32, step: f64) -> f64 {
    let raw = if is_long(side) {
        anchor - f64::from(k) * spacing
    } else {
        anchor + f64::from(k) * spacing
    };
    if is_long(side) {
        round_down(raw, step)
    } else {
        round_up(raw, step)
    }
}

fn tp_price(side: BookSide, entry: f64, tp_grids: f64, spacing: f64, step: f64) -> f64 {
    let raw = if is_long(side) {
        entry + tp_grids * spacing
    } else {
        entry - tp_grids * spacing
    };
    if is_long(side) {
        round_up(raw, step)
    } else {
        round_down(raw, step)
    }
}

fn level_qty(
    params: &UniversalGridParams,
    balance: f64,
    price: f64,
    k: u32,
    exchange: &ExchangeParams,
) -> f64 {
    let base = match params.qty_rule {
        QtyRule::FixedQuantity => params.qty_value,
        QtyRule::FixedNotional => params.qty_value / price,
        QtyRule::EquityPct => balance * params.qty_value / price,
    };
    let scaled = base * params.qty_multiplier.powi(k as i32 - 1);
    round_down(scaled, exchange.qty_step)
}

fn qty_meets_venue_minimum(qty: f64, price: f64, exchange: &ExchangeParams) -> bool {
    if qty + QTY_EPS < exchange.min_qty {
        return false;
    }
    let notional = qty * price * exchange.c_mult;
    exchange.min_cost <= 0.0 || notional + 1e-8 >= exchange.min_cost
}

fn round_down(value: f64, step: f64) -> f64 {
    if step <= 0.0 {
        return value;
    }
    (value / step + 1e-9).floor() * step
}

fn round_up(value: f64, step: f64) -> f64 {
    if step <= 0.0 {
        return value;
    }
    (value / step - 1e-9).ceil() * step
}

pub(crate) fn reference_price(book: &OrderBook) -> Option<f64> {
    if book.bid.is_finite() && book.ask.is_finite() && book.bid > 0.0 && book.ask > 0.0 {
        Some((book.bid + book.ask) * 0.5)
    } else if book.bid.is_finite() && book.bid > 0.0 {
        Some(book.bid)
    } else if book.ask.is_finite() && book.ask > 0.0 {
        Some(book.ask)
    } else {
        None
    }
}

fn same_price(left: f64, right: f64, step: f64) -> bool {
    (left - right).abs() <= (step * 0.5).max(1e-8)
}

fn remember_trade(ledger: &mut GridLedger, trade_id: &str, timestamp_ms: u64) -> bool {
    if trade_id.is_empty() {
        return false;
    }
    if timestamp_ms < ledger.seen_floor_ms {
        // Every id up to the floor has already been evicted; the fill is a
        // replay of something already applied.
        return false;
    }
    if ledger.seen_trade_ids.iter().any(|seen| seen == trade_id) {
        return false;
    }
    // Align before appending. A state file written by an older build may carry
    // ids without timestamps; padding after the push would put the new
    // timestamp at index 0 and shift every historical id by one, which inflates
    // `seen_floor_ms` on the next eviction and makes the following real fill
    // look like a replay. Padding first keeps index alignment: the historical
    // ids get 0 (unknown, floor stays put) and the new timestamp lands last.
    if ledger.seen_trade_ms.len() < ledger.seen_trade_ids.len() {
        ledger
            .seen_trade_ms
            .resize(ledger.seen_trade_ids.len(), 0);
    } else if ledger.seen_trade_ms.len() > ledger.seen_trade_ids.len() {
        ledger.seen_trade_ms.truncate(ledger.seen_trade_ids.len());
    }
    ledger.seen_trade_ids.push(trade_id.to_string());
    ledger.seen_trade_ms.push(timestamp_ms);
    if ledger.seen_trade_ids.len() > SEEN_TRADE_CAP {
        let drop = ledger.seen_trade_ids.len() - SEEN_TRADE_CAP;
        let evicted_floor = ledger.seen_trade_ms.drain(0..drop).max().unwrap_or(0);
        ledger.seen_floor_ms = ledger
            .seen_floor_ms
            .max(evicted_floor.saturating_add(1));
        ledger.seen_trade_ids.drain(0..drop);
    }
    true
}

/// Whether a limit order at `limit` could have produced a fill at `price`.
/// Buy-side limits fill at or below the limit; sell-side limits fill at or
/// above it. A GTC limit can trade through its own price when the book gaps,
/// and that fill is still ours (spec §12 records the actual fill price).
fn limit_accepts(book_side: BookSide, is_entry: bool, limit: f64, price: f64, step: f64) -> bool {
    let buy = (is_entry && is_long(book_side)) || (!is_entry && !is_long(book_side));
    if buy {
        price <= limit + step * 0.5
    } else {
        price >= limit - step * 0.5
    }
}

/// Pick the intent that should absorb the next slice of a fill. Exact price
/// matches win; otherwise the most aggressive live intent that the fill could
/// have hit (highest buy limit, lowest sell limit) is chosen, mirroring
/// exchange price priority when several grid orders trade in one gap.
fn best_intent_for_fill(ledger: &GridLedger, fill: &GridFill, step: f64) -> Option<usize> {
    let mut best: Option<(usize, bool, f64)> = None;
    for (index, intent) in ledger.intents.iter().enumerate() {
        let kind_matches = (fill.is_entry && intent.kind == IntentKind::Entry)
            || (!fill.is_entry && intent.kind == IntentKind::Tp);
        if !kind_matches || intent.book_side != fill.book_side {
            continue;
        }
        if intent.qty - intent.filled_qty <= QTY_EPS {
            continue;
        }
        let exact = same_price(intent.price, fill.price, step);
        if !exact && !limit_accepts(intent.book_side, fill.is_entry, intent.price, fill.price, step)
        {
            continue;
        }
        let buy = (fill.is_entry && is_long(fill.book_side))
            || (!fill.is_entry && !is_long(fill.book_side));
        let aggressiveness = if buy { intent.price } else { -intent.price };
        let better = match best {
            None => true,
            Some((_, best_exact, best_aggr)) => {
                (exact && !best_exact) || (exact == best_exact && aggressiveness > best_aggr)
            }
        };
        if better {
            best = Some((index, exact, aggressiveness));
        }
    }
    best.map(|(index, _, _)| index)
}

fn apply_fills(
    params: &UniversalGridParams,
    ledger: &mut GridLedger,
    fills: &[GridFill],
    step: f64,
) {
    for fill in fills {
        if fill.qty <= QTY_EPS {
            continue;
        }
        if fill.timestamp_ms < ledger.started_ms {
            // Fills older than this instance belong to whatever position was
            // carried in; they are accounted through `carried_mode`, not here.
            continue;
        }
        if !remember_trade(ledger, &fill.trade_id, fill.timestamp_ms) {
            continue;
        }
        let mut left = fill.qty;
        let mut taken_by_carried = 0.0;
        while left > QTY_EPS {
            let Some(index) = best_intent_for_fill(ledger, fill, step) else {
                break;
            };
            let intent = &mut ledger.intents[index];
            let room = (intent.qty - intent.filled_qty).max(0.0);
            let take = room.min(left);
            if take <= QTY_EPS {
                break;
            }
            intent.filled_qty += take;
            intent.fill_notional += fill.price * take;
            if intent.carried {
                // Carried take-profits are not grid lots; their position is
                // decremented on the fill itself so partial fills stay in
                // sync with the exchange.
                taken_by_carried += take;
                ledger.carried_qty = (ledger.carried_qty - take).max(0.0);
            }
            left -= take;
        }
        if !fill.is_entry {
            // One ticket can cover both a carried take-profit and grid lots.
            // Only the part that was not already booked against the carried
            // position may reduce lots, otherwise the mixed fill would leave
            // the grid lots untouched and drift the ledger.
            let grid_qty = (fill.qty - taken_by_carried).max(0.0);
            if grid_qty > QTY_EPS {
                let mut lot_fill = fill.clone();
                lot_fill.qty = grid_qty;
                reduce_lots(params, ledger, &lot_fill, step);
            }
        }
    }
}

fn reduce_lots(params: &UniversalGridParams, ledger: &mut GridLedger, fill: &GridFill, step: f64) {
    let mut left = fill.qty;
    let closing = ledger.phase == GridPhase::Closing;
    for lot in ledger.lots.iter_mut() {
        if left <= QTY_EPS || lot.qty <= QTY_EPS || lot.book_side != fill.book_side {
            continue;
        }
        if !closing && !limit_accepts(lot.book_side, false, lot.tp_price, fill.price, step) {
            continue;
        }
        let take = lot.qty.min(left);
        ledger.realized_pnl += gross_pnl(lot.book_side, lot.entry_price, fill.price, take)
            - params.fee_rate.max(0.0) * fill.price * take;
        lot.qty -= take;
        left -= take;
    }
    ledger.lots.retain(|lot| lot.qty > QTY_EPS);
    prune_lot_marks(ledger);
    if closing && left > QTY_EPS && ledger.carried_side == fill.book_side {
        // Flatten orders cover lots and the carried position in one ticket.
        let take = ledger.carried_qty.min(left);
        ledger.carried_qty -= take;
    }
}

/// Drop rejection bookkeeping for lots that no longer exist. Lot ids are never
/// reused, so a stale entry cannot leak into a new lot, but the host reports
/// `dead_lots` verbatim and would keep warning about a position that is gone.
fn prune_lot_marks(ledger: &mut GridLedger) {
    let live: Vec<u64> = ledger.lots.iter().map(|lot| lot.id).collect();
    ledger.tp_reject_strikes.retain(|(id, _)| live.contains(id));
    ledger.dead_lots.retain(|id| live.contains(id));
}

fn gross_pnl(side: BookSide, entry: f64, exit: f64, qty: f64) -> f64 {
    if is_long(side) {
        (exit - entry) * qty
    } else {
        (entry - exit) * qty
    }
}

fn mark_snapshot(ledger: &mut GridLedger, open_orders: &[GridOpenOrder], step: f64) {
    for intent in ledger.intents.iter_mut() {
        intent.seen = false;
    }
    let mut used = vec![false; open_orders.len()];
    for intent in ledger.intents.iter_mut() {
        if let Some((idx, _)) = open_orders.iter().enumerate().find(|(idx, order)| {
            !used[*idx]
                && order.is_entry == (intent.kind == IntentKind::Entry)
                && order.book_side == intent.book_side
                && same_price(order.price, intent.price, step)
        }) {
            used[idx] = true;
            intent.seen = true;
        }
    }
}

fn finalize_intents(
    params: &UniversalGridParams,
    ledger: &mut GridLedger,
    now_ms: u64,
    step: f64,
) {
    let mut lots = Vec::new();
    let mut retries = Vec::new();
    let mut tp_strikes = Vec::new();
    ledger.intents.retain(|intent| {
        let full = intent.filled_qty + QTY_EPS >= intent.qty;
        let aged = now_ms.saturating_sub(intent.placed_ms) >= intent_grace_ms(params, intent.kind);
        let terminal = full || (!intent.seen && aged);
        if !terminal {
            return true;
        }
        if intent.kind == IntentKind::Entry && intent.filled_qty > QTY_EPS {
            lots.push(intent.clone());
        } else if intent.kind == IntentKind::Entry {
            let backoff = (params.cooldown_seconds.max(params.reject_backoff_seconds) * 1000.0) as u64;
            retries.push((intent.book_side, intent.level, now_ms.saturating_add(backoff.max(1))));
        } else if intent.kind == IntentKind::Tp
            && !intent.seen
            && intent.lot_id != 0
            && !intent.cancel_requested
        {
            // A take-profit that aged out without ever appearing in the
            // snapshot: the venue never accepted it. A cancel the strategy
            // asked for is not a rejection, and a carried order has no lot.
            tp_strikes.push(intent.lot_id);
        }
        false
    });
    for lot_id in tp_strikes {
        match ledger
            .tp_reject_strikes
            .iter_mut()
            .find(|(id, _)| *id == lot_id)
        {
            Some((_, count)) => *count = count.saturating_add(1),
            None => ledger.tp_reject_strikes.push((lot_id, 1)),
        }
    }
    for intent in lots {
        spawn_lot(params, ledger, &intent, step);
    }
    for (side, level, when) in retries {
        let bucket = if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
            &mut ledger.short_retry_not_before
        } else {
            &mut ledger.retry_not_before
        };
        bucket.retain(|(existing, _)| *existing != level);
        bucket.push((level, when));
    }
}

fn spawn_lot(params: &UniversalGridParams, ledger: &mut GridLedger, intent: &GridIntent, step: f64) {
    let qty = intent.filled_qty;
    if qty <= QTY_EPS {
        return;
    }
    let entry = intent.fill_notional / qty;
    let tp = tp_price(intent.book_side, entry, params.tp_grids, intent.spacing, step);
    ledger.realized_pnl -= params.fee_rate.max(0.0) * entry * qty;
    ledger.lots.push(GridLot {
        id: ledger.next_lot_id,
        qty,
        entry_price: entry,
        tp_price: tp,
        generation: intent.generation,
        level: intent.level,
        book_side: intent.book_side,
    });
    ledger.next_lot_id += 1;
}

fn check_position_consistency(
    params: &UniversalGridParams,
    ledger: &mut GridLedger,
    long_qty: f64,
    short_qty: f64,
    qty_step: f64,
    now_ms: u64,
) -> [bool; 2] {
    let tolerance = (qty_step * 0.51).max(1e-8);
    let stopped = matches!(ledger.phase, GridPhase::Stopped);
    // Set only while a disagreement on some leg is inside its grace window;
    // the window is shared across legs, so a disagreement that appears later
    // inherits the earlier start. That only ever shortens a later leg's wait.
    let mut mismatch_in_grace = false;
    // Per-leg grace flags, returned so the caller can suppress new entry
    // orders on a mismatched leg for this cycle (see `step`).
    let mut in_grace = [false, false];
    // Both legs are checked, not just the enabled ones: an opposite-side
    // position that this instance cannot manage must not be silently ignored.
    for (side_idx, side) in [BookSide::Long, BookSide::Short].into_iter().enumerate() {
        let position = if side == BookSide::Long { long_qty } else { short_qty };
        let active = active_sides(params).contains(&side);
        let expected = if !active {
            0.0
        } else {
            let ignored = if params.direction_mode == DirectionMode::Neutral {
                if side == BookSide::Long { ledger.ignored_long_qty } else { ledger.ignored_short_qty }
            } else {
                ledger.ignored_qty
            };
            if stopped {
                // A stopped instance may only hold the positions it was told to
                // leave alone; anything else means a late fill went unmanaged.
                ignored
            } else {
                let lots = ledger
                    .lots
                    .iter()
                    .filter(|lot| lot.book_side == side)
                    .map(|lot| lot.qty)
                    .sum::<f64>();
                let pending = ledger
                    .intents
                    .iter()
                    .filter(|intent| intent.kind == IntentKind::Entry && intent.book_side == side)
                    .map(|intent| intent.filled_qty)
                    .sum::<f64>();
                let carried = if ledger.carried_side == side { ledger.carried_qty } else { 0.0 };
                lots + pending + carried + ignored
            }
        };
        if (position - expected).abs() > tolerance {
            if stopped {
                // Already-stopped instances hold no grid state worth waiting
                // for; an unmanaged position there needs the operator at once.
                ledger.phase = GridPhase::Halted;
                ledger.halt_reason = "stopped_with_position".into();
                return [false, false];
            }
            if matches!(ledger.phase, GridPhase::Halted) {
                return [false, false];
            }
            // Either direction is a fill the host has not booked yet: a
            // take-profit booked late makes the venue hold *less* than the
            // ledger, an entry booked late makes it hold *more* (two fills
            // in one refresh cohort, one booked, look exactly like this).
            // Both wait out MISMATCH_GRACE_MS for the next fills fetch to
            // book the missing fill; halting on the first reading would park
            // the ledger in the terminal Halted state over a fill that was
            // already on its way. A manual venue trade also waits out the
            // window, then halts the same way.
            if ledger.mismatch_since_ms == 0 {
                ledger.mismatch_since_ms = now_ms.max(1);
            }
            if now_ms.saturating_sub(ledger.mismatch_since_ms) < MISMATCH_GRACE_MS {
                // `continue`, not `return`: a grace window on this leg must
                // not skip the other leg's check this cycle.
                mismatch_in_grace = true;
                in_grace[side_idx] = true;
                continue;
            }
            ledger.phase = GridPhase::Halted;
            ledger.halt_reason = "position_mismatch".into();
            return [false, false];
        }
    }
    if !mismatch_in_grace {
        ledger.mismatch_since_ms = 0;
    }
    in_grace
}

fn exit_triggered(params: &UniversalGridParams, ledger: &GridLedger, book: &OrderBook, now_ms: u64) -> bool {
    let Some(reference) = reference_price(book) else {
        return false;
    };
    if params.timeout_seconds > 0.0 {
        let limit = ledger.started_ms.saturating_add((params.timeout_seconds * 1000.0) as u64);
        if now_ms >= limit {
            return true;
        }
    }
    if params.stop_type != StopType::None {
        let down = params.stop_loss_down_value;
        let up = params.stop_loss_up_value;
        let down_hit = match params.stop_type {
            StopType::GridsFromAnchor if down > 0.0 => reference <= ledger.anchor - down * ledger.spacing,
            StopType::PctFromAnchor if down > 0.0 => reference <= ledger.anchor * (1.0 - down),
            StopType::AbsolutePrice if down > 0.0 => reference <= down,
            _ => false,
        };
        let up_hit = match params.stop_type {
            StopType::GridsFromAnchor if up > 0.0 => reference >= ledger.anchor + up * ledger.spacing,
            StopType::PctFromAnchor if up > 0.0 => reference >= ledger.anchor * (1.0 + up),
            StopType::AbsolutePrice if up > 0.0 => reference >= up,
            _ => false,
        };
        let hit = match params.direction_mode {
            DirectionMode::Long => down_hit,
            DirectionMode::Short => up_hit,
            DirectionMode::Neutral => down_hit || up_hit,
        };
        if hit {
            return true;
        }
    }
    if ledger.equity_snapshot > 0.0 && (params.take_profit_pct > 0.0 || params.stop_loss_pct > 0.0) {
        let pnl = ledger.realized_pnl + unrealized(params, ledger, reference);
        let ratio = pnl / ledger.equity_snapshot;
        if params.take_profit_pct > 0.0 && ratio >= params.take_profit_pct {
            return true;
        }
        if params.stop_loss_pct > 0.0 && ratio <= -params.stop_loss_pct {
            return true;
        }
    }
    false
}

fn unrealized(params: &UniversalGridParams, ledger: &GridLedger, reference: f64) -> f64 {
    let fee = params.fee_rate.max(0.0);
    ledger.lots.iter().map(|lot| {
        gross_pnl(lot.book_side, lot.entry_price, reference, lot.qty) - fee * reference * lot.qty
    }).sum()
}

fn follow_anchor(
    params: &UniversalGridParams,
    ledger: &GridLedger,
    reference: f64,
    trigger: f64,
) -> Option<f64> {
    let up_beyond = reference - (ledger.anchor + trigger * ledger.spacing);
    let down_beyond = (ledger.anchor - trigger * ledger.spacing) - reference;
    if params.direction_mode != DirectionMode::Short && up_beyond > 0.0 {
        let steps = (up_beyond / ledger.spacing).ceil().max(1.0);
        Some(ledger.anchor + steps * ledger.spacing)
    } else if params.direction_mode != DirectionMode::Long && down_beyond > 0.0 {
        let steps = (down_beyond / ledger.spacing).ceil().max(1.0);
        Some(ledger.anchor - steps * ledger.spacing)
    } else {
        None
    }
}

fn maybe_move(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    ledger: &mut GridLedger,
) {
    if params.move_mode == MoveMode::Fixed || ledger.phase != GridPhase::Running {
        return;
    }
    let Some(reference) = reference_price(book) else {
        return;
    };
    let trigger = params.move_trigger_grids;
    let down_levels = f64::from(level_count(params, BookSide::Long));
    let up_levels = f64::from(level_count(params, BookSide::Short));
    let proposed = match params.move_mode {
        MoveMode::Fixed => None,
        MoveMode::Follow => follow_anchor(params, ledger, reference, trigger),
        MoveMode::Reset => {
            let lower = ledger.anchor - (down_levels + trigger) * ledger.spacing;
            let upper = ledger.anchor + (up_levels + trigger) * ledger.spacing;
            let down = params.direction_mode != DirectionMode::Short
                && (reference < lower
                    || (trigger == 0.0 && down_levels > 0.0 && reference <= ledger.anchor - down_levels * ledger.spacing));
            let up = params.direction_mode != DirectionMode::Long
                && (reference > upper
                    || (trigger == 0.0 && up_levels > 0.0 && reference >= ledger.anchor + up_levels * ledger.spacing));
            if down || up {
                Some(reference)
            } else {
                None
            }
        }
    };
    let Some(anchor) = proposed else {
        return;
    };
    let burst = params.move_mode == MoveMode::Reset;
    match validate_lines(params, exchange, anchor, balance) {
        Ok(spacing) => {
            ledger.generation = ledger.generation.saturating_add(1);
            ledger.anchor = anchor;
            ledger.spacing = spacing;
            ledger.entry_burst = burst;
            ledger.short_entry_burst = burst;
            for intent in ledger.intents.iter_mut() {
                if intent.kind == IntentKind::Entry && intent.generation != ledger.generation {
                    intent.cancel_requested = true;
                }
            }
        }
        Err(reason) => {
            ledger.phase = GridPhase::Halted;
            ledger.halt_reason = reason;
            for intent in ledger.intents.iter_mut() {
                if intent.kind == IntentKind::Entry {
                    intent.cancel_requested = true;
                }
            }
        }
    }
}

fn gate_burst(ledger: &GridLedger, params: &UniversalGridParams, side: BookSide) -> bool {
    if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        ledger.short_entry_burst
    } else {
        ledger.entry_burst
    }
}

fn gate_last_entry(ledger: &GridLedger, params: &UniversalGridParams, side: BookSide) -> u64 {
    if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        ledger.short_last_entry_ms
    } else {
        ledger.last_entry_ms
    }
}

fn set_gate_entry(ledger: &mut GridLedger, params: &UniversalGridParams, side: BookSide, now_ms: u64) {
    if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        ledger.short_last_entry_ms = now_ms;
        ledger.short_entry_burst = false;
    } else {
        ledger.last_entry_ms = now_ms;
        ledger.entry_burst = false;
    }
}

fn retry_list<'a>(ledger: &'a GridLedger, params: &UniversalGridParams, side: BookSide) -> &'a [(u32, u64)] {
    if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        &ledger.short_retry_not_before
    } else {
        &ledger.retry_not_before
    }
}

/// First-entry EMA gate, mirroring trailing_martingale's `initial` mode: while
/// a side has nothing filled yet (no lot, nothing carried, no partly filled
/// entry intent), fresh entries wait until the reference price reaches the
/// EMA band edge — long at or below `lower * (1 - dist)`, short at or above
/// `upper * (1 + dist)`. Once anything has filled on the side the gate lifts
/// permanently for that deployment cycle (until the side is flat again, when
/// it applies to the next first entry just like trailing_martingale's).
/// Already-resting orders are never cancelled by the gate; it only stops new
/// placements. Missing band data fails closed for fresh placements.
fn initial_ema_gate_allows(
    params: &UniversalGridParams,
    side: BookSide,
    ledger: &GridLedger,
    book: &OrderBook,
    ema_bands: EMABands,
) -> bool {
    if params.ema_gate_mode != EmaGateMode::Initial {
        return true;
    }
    let is_initial = !ledger
        .lots
        .iter()
        .any(|lot| lot.book_side == side && lot.qty > QTY_EPS)
        && !(ledger.carried_side == side && ledger.carried_qty > QTY_EPS)
        && !ledger.intents.iter().any(|intent| {
            intent.kind == IntentKind::Entry
                && intent.book_side == side
                && intent.filled_qty > QTY_EPS
        });
    if !is_initial {
        return true;
    }
    let Some(reference) = reference_price(book) else {
        return false;
    };
    if is_long(side) {
        ema_bands.lower.is_finite()
            && ema_bands.lower > 0.0
            && reference <= ema_bands.lower * (1.0 - params.initial_ema_dist)
    } else {
        ema_bands.upper.is_finite()
            && ema_bands.upper > 0.0
            && reference >= ema_bands.upper * (1.0 + params.initial_ema_dist)
    }
}

fn plan_entries(
    params: &UniversalGridParams,
    side: BookSide,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    now_ms: u64,
    ledger: &mut GridLedger,
    ema_bands: EMABands,
) -> Vec<Order> {
    if ledger.phase != GridPhase::Running {
        return Vec::new();
    }
    let levels = level_count(params, side);
    if levels == 0 {
        return Vec::new();
    }
    let max_n = if params.max_active_entries <= 0.0 {
        levels as usize
    } else {
        params.max_active_entries as usize
    };
    let cooldown_ms = (params.cooldown_seconds * 1000.0) as u64;
    let burst = gate_burst(ledger, params, side) || cooldown_ms == 0;
    let gate_open = burst || now_ms.saturating_sub(gate_last_entry(ledger, params, side)) >= cooldown_ms;
    let fresh_allowed = initial_ema_gate_allows(params, side, ledger, book, ema_bands);
    let ask = book.ask;
    let bid = book.bid;

    let mut live: Vec<usize> = ledger
        .intents
        .iter()
        .enumerate()
        .filter(|(_, intent)| {
            intent.kind == IntentKind::Entry
                && intent.book_side == side
                && intent.generation == ledger.generation
                // A cancelled order keeps its slot until the snapshot stops
                // showing it. Treating it as gone the moment the cancel is
                // requested would let the kernel run one entry over
                // `max_active_entries` while the exchange still has it resting.
                && if intent.cancel_requested {
                    intent.seen
                } else {
                    intent.seen
                        || now_ms.saturating_sub(intent.placed_ms) < intent_grace_ms(params, IntentKind::Entry)
                }
        })
        .map(|(index, _)| index)
        .collect();

    let mut fresh: Vec<u32> = Vec::new();
    let passive_empty: Vec<u32> = (1..=levels)
        .filter(|k| {
            let price = level_price(side, ledger.anchor, ledger.spacing, *k, exchange.price_step);
            let passive = if is_long(side) {
                ask.is_finite() && price < ask
            } else {
                bid.is_finite() && price > bid
            };
            let retry = retry_list(ledger, params, side)
                .iter()
                .find(|(level, _)| level == k)
                .map(|(_, when)| *when)
                .unwrap_or(0);
            let occupied = ledger.lots.iter().any(|lot| {
                lot.book_side == side && lot.generation == ledger.generation && lot.level == *k && lot.qty > QTY_EPS
            }) || ledger.intents.iter().any(|intent| {
                intent.book_side == side && intent.kind == IntentKind::Entry && intent.generation == ledger.generation && intent.level == *k
            });
            passive && retry <= now_ms && !occupied
        })
        .collect();

    let mut activated = false;
    for level in passive_empty {
        let price = level_price(side, ledger.anchor, ledger.spacing, level, exchange.price_step);
        let qty = level_qty(params, balance, price, level, exchange);
        if !qty_meets_venue_minimum(qty, price, exchange) {
            // `equity_pct` sizes shrink with the balance; a level that can no
            // longer meet the venue minimum must be skipped instead of being
            // emitted and rejected by the Python validator as fatal.
            continue;
        }
        if live.len() + fresh.len() < max_n {
            if !gate_open && !activated {
                break;
            }
            if !fresh_allowed {
                break;
            }
            if !fits_cap(params, side, ledger, &live, &fresh, qty, price, balance, exchange) {
                break;
            }
            fresh.push(level);
            activated = true;
            if !burst {
                break;
            }
        } else if entry_cancel_pending(ledger, side) {
            // One unconfirmed cancel at a time. Starting a second replacement
            // while the exchange still shows the first cancelled order would
            // leave two cancels in flight and one extra order resting.
            continue;
        } else if let Some(far_pos) = farthest_live(ledger, &live) {
            let far_level = ledger.intents[live[far_pos]].level;
            if level >= far_level || (!gate_open && !activated) || !fresh_allowed {
                continue;
            }
            let dropped = live.remove(far_pos);
            if !fits_cap(params, side, ledger, &live, &fresh, qty, price, balance, exchange) {
                live.insert(far_pos, dropped);
                break;
            }
            ledger.intents[dropped].cancel_requested = true;
            fresh.push(level);
            activated = true;
            if !burst {
                break;
            }
        }
    }
    if activated {
        set_gate_entry(ledger, params, side, now_ms);
    }
    let mut orders = Vec::new();
    for index in &live {
        let intent = &ledger.intents[*index];
        if intent.cancel_requested {
            // The cancel is already in flight; re-advertising the order would
            // re-place what the executor is about to remove.
            continue;
        }
        let remaining = (intent.qty - intent.filled_qty).max(0.0);
        if remaining + QTY_EPS < exchange.min_qty {
            // A partially filled order can leave a remainder below the venue
            // minimum; stop advertising it and let the snapshot cancel it.
            continue;
        }
        // Only the unfilled remainder may be re-issued: the executor matches
        // orders by (price, qty), and re-sending the full size would double the
        // already-filled part.
        orders.push(signed_order(side, intent.price, remaining, true));
    }
    for level in fresh {
        let price = level_price(side, ledger.anchor, ledger.spacing, level, exchange.price_step);
        let qty = level_qty(params, balance, price, level, exchange);
        ledger.intents.push(GridIntent {
            kind: IntentKind::Entry,
            level,
            lot_id: 0,
            price,
            qty,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: now_ms,
            generation: ledger.generation,
            spacing: ledger.spacing,
            cancel_requested: false,
            seen: false,
            book_side: side,
            carried: false,
        });
        orders.push(signed_order(side, price, qty, true));
    }
    orders
}

fn farthest_live(ledger: &GridLedger, live: &[usize]) -> Option<usize> {
    live.iter()
        .enumerate()
        // An order that is already being cancelled cannot be replaced again.
        .filter(|(_, index)| !ledger.intents[**index].cancel_requested)
        .max_by_key(|(_, index)| ledger.intents[**index].level)
        .map(|(pos, _)| pos)
}

/// Whether this side already has an entry cancel the exchange has not acted on
/// yet. Entry replacement waits for it, so the resting count never exceeds
/// `max_active_entries`.
fn entry_cancel_pending(ledger: &GridLedger, side: BookSide) -> bool {
    ledger.intents.iter().any(|intent| {
        intent.kind == IntentKind::Entry
            && intent.book_side == side
            && intent.generation == ledger.generation
            && intent.cancel_requested
            && intent.seen
    })
}

fn fits_cap(
    params: &UniversalGridParams,
    side: BookSide,
    ledger: &GridLedger,
    live: &[usize],
    fresh: &[u32],
    extra_qty: f64,
    extra_price: f64,
    balance: f64,
    exchange: &ExchangeParams,
) -> bool {
    let mut qty = ledger.lots.iter().map(|lot| lot.qty).sum::<f64>() + extra_qty;
    let mut notional = ledger.lots.iter().map(|lot| lot.qty * lot.entry_price).sum::<f64>()
        + extra_qty * extra_price;
    for index in live {
        let intent = &ledger.intents[*index];
        let rest = (intent.qty - intent.filled_qty).max(0.0);
        qty += rest;
        notional += rest * intent.price;
    }
    for level in fresh {
        let price = level_price(side, ledger.anchor, ledger.spacing, *level, exchange.price_step);
        let q = level_qty(params, balance, price, *level, exchange);
        qty += q;
        notional += q * price;
    }
    if params.max_position_qty > 0.0 && qty > params.max_position_qty + QTY_EPS {
        return false;
    }
    if params.max_notional > 0.0 && notional > params.max_notional + 1e-6 {
        return false;
    }
    true
}

fn tp_gate_open(ledger: &GridLedger, params: &UniversalGridParams, side: BookSide, now_ms: u64) -> bool {
    let (placed, last) = if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        (ledger.short_tp_placed_once, ledger.short_last_tp_ms)
    } else {
        (ledger.tp_placed_once, ledger.last_tp_ms)
    };
    let cooldown_ms = (params.tp_cooldown_seconds * 1000.0) as u64;
    !placed || cooldown_ms == 0 || now_ms.saturating_sub(last) >= cooldown_ms
}

fn mark_tp_placed(ledger: &mut GridLedger, params: &UniversalGridParams, side: BookSide, now_ms: u64) {
    if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
        ledger.short_tp_placed_once = true;
        ledger.short_last_tp_ms = now_ms;
    } else {
        ledger.tp_placed_once = true;
        ledger.last_tp_ms = now_ms;
    }
}

fn plan_takes(
    params: &UniversalGridParams,
    side: BookSide,
    now_ms: u64,
    ledger: &mut GridLedger,
) -> Vec<Order> {
    // Halted keeps managing existing take-profits; only entries and moves stop.
    let mut lots: Vec<usize> = ledger
        .lots
        .iter()
        .enumerate()
        // A dead lot gets no more take-profit attempts, and it must not eat a
        // slot either: with `max_active_tp = 1` one dead lot would otherwise
        // block every later lot's take-profit for as long as it stays open.
        .filter(|(_, lot)| {
            lot.book_side == side && lot.qty > QTY_EPS && !ledger.dead_lots.contains(&lot.id)
        })
        .map(|(index, _)| index)
        .collect();
    lots.sort_by(|left, right| {
        let a = ledger.lots[*left].tp_price;
        let b = ledger.lots[*right].tp_price;
        if is_long(side) {
            a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
        } else {
            b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
        }
    });
    let slots = params.max_active_tp as usize;
    let chosen: Vec<usize> = lots.into_iter().take(slots).collect();
    let cooldown_ms = (params.tp_cooldown_seconds * 1000.0) as u64;
    let gate_open = tp_gate_open(ledger, params, side, now_ms);
    let mut placed_new = false;
    let mut orders: Vec<(f64, f64)> = Vec::new();
    for lot_index in &chosen {
        let (lot_id, price, qty, level, generation) = {
            let lot = &ledger.lots[*lot_index];
            (lot.id, lot.tp_price, lot.qty, lot.level, lot.generation)
        };
        let has_existing = ledger.intents.iter().any(|intent| {
            intent.kind == IntentKind::Tp
                && intent.book_side == side
                && intent.lot_id == lot_id
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < intent_grace_ms(params, IntentKind::Tp))
                && !intent.cancel_requested
        });
        if has_existing {
            // Only an order actually seen in the snapshot ends a rejection
            // streak. Clearing on the grace window alone would reset the
            // count every cycle between placement and expiry, so the streak
            // could never reach the limit at live cycle rates.
            let resting_seen = ledger.intents.iter().any(|intent| {
                intent.kind == IntentKind::Tp
                    && intent.book_side == side
                    && intent.lot_id == lot_id
                    && intent.seen
                    && !intent.cancel_requested
            });
            if resting_seen {
                ledger.tp_reject_strikes.retain(|(id, _)| *id != lot_id);
                ledger.dead_lots.retain(|id| *id != lot_id);
            }
            orders.push((price, qty));
            continue;
        }
        let strikes = ledger
            .tp_reject_strikes
            .iter()
            .find(|(id, _)| *id == lot_id)
            .map(|(_, count)| *count)
            .unwrap_or(0);
        if strikes >= TP_REJECT_LIMIT {
            // The venue has refused this take-profit TP_REJECT_LIMIT times in a
            // row. Retrying only floods it, and the lot is unprotected either
            // way, so stop and let the host report the dead position.
            if !ledger.dead_lots.contains(&lot_id) {
                ledger.dead_lots.push(lot_id);
            }
            continue;
        }
        if !gate_open || (placed_new && cooldown_ms > 0) {
            continue;
        }
        ledger.intents.push(GridIntent {
            kind: IntentKind::Tp,
            level,
            lot_id,
            price,
            qty,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: now_ms,
            generation,
            spacing: ledger.spacing,
            cancel_requested: false,
            seen: false,
            book_side: side,
            carried: false,
        });
        orders.push((price, qty));
        placed_new = true;
        mark_tp_placed(ledger, params, side, now_ms);
    }
    // Spec §5.3: place the incoming take-profit first, and only cancel the far
    // one once the replacement is confirmed resting. Phase 1 has no ack
    // handshake, so the snapshot's `seen` flag stands in for the ack. Until
    // then the displaced orders stay in the ideal set, which keeps the position
    // protected instead of opening a naked window.
    let keep: Vec<u64> = chosen.iter().map(|index| ledger.lots[*index].id).collect();
    let replacements_confirmed = chosen.iter().all(|index| {
        let lot_id = ledger.lots[*index].id;
        ledger.intents.iter().any(|intent| {
            intent.kind == IntentKind::Tp
                && intent.book_side == side
                && intent.lot_id == lot_id
                && !intent.cancel_requested
                && intent.seen
        })
    });
    if !replacements_confirmed {
        for intent in ledger.intents.iter() {
            if intent.kind != IntentKind::Tp
                || intent.book_side != side
                || intent.carried
                || intent.cancel_requested
                || keep.contains(&intent.lot_id)
            {
                continue;
            }
            // Only keep it while the lot is still there; a closed lot must not
            // leave a sell order with nothing behind it.
            let Some(lot) = ledger
                .lots
                .iter()
                .find(|lot| lot.id == intent.lot_id && lot.qty > QTY_EPS)
            else {
                continue;
            };
            let remaining = (intent.qty - intent.filled_qty).max(0.0).min(lot.qty);
            if remaining > QTY_EPS {
                orders.push((intent.price, remaining));
            }
        }
    }
    if gate_open && replacements_confirmed {
        // Match by lot id, not by price: two lots can share a take-profit price,
        // and a price match would keep an order the exchange is about to cancel.
        for intent in ledger.intents.iter_mut() {
            if intent.kind != IntentKind::Tp
                || intent.book_side != side
                || intent.carried
                || keep.contains(&intent.lot_id)
            {
                continue;
            }
            intent.cancel_requested = true;
        }
    }
    if ledger.carried_qty > QTY_EPS && ledger.carried_side == side {
        let resting = ledger.intents.iter().any(|intent| {
            intent.carried
                && intent.book_side == side
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < intent_grace_ms(params, IntentKind::Tp))
        });
        if !resting {
            ledger.intents.push(GridIntent {
                kind: IntentKind::Tp,
                level: 0,
                lot_id: 0,
                price: params.carried_tp_price,
                qty: ledger.carried_qty,
                filled_qty: 0.0,
                fill_notional: 0.0,
                placed_ms: now_ms,
                generation: ledger.generation,
                spacing: ledger.spacing,
                cancel_requested: false,
                seen: false,
                book_side: side,
                carried: true,
            });
        }
        orders.push((params.carried_tp_price, ledger.carried_qty));
    }
    merge_orders(side, orders, false)
}

fn plan_flatten(
    params: &UniversalGridParams,
    side: BookSide,
    book: &OrderBook,
    exchange: &ExchangeParams,
    ledger: &GridLedger,
    position_qty: f64,
) -> Vec<Order> {
    // Closing means "be flat", so the venue position is the only truth. The
    // ledger can be wrong in either direction after a mismatch: using its total
    // leaves a residual when it under-counts (manual entries, lost fill
    // reports), and over-counts are rejected as an over-close by the Python
    // validator. Positions the operator asked to leave alone are excluded.
    let ignored = if params.direction_mode == DirectionMode::Neutral {
        if side == BookSide::Long {
            ledger.ignored_long_qty
        } else {
            ledger.ignored_short_qty
        }
    } else {
        ledger.ignored_qty
    };
    let qty = (position_qty - ignored).max(0.0);
    if qty <= QTY_EPS {
        return Vec::new();
    }
    let price = if is_long(side) {
        round_down(book.bid, exchange.price_step)
    } else {
        round_up(book.ask, exchange.price_step)
    };
    if !(price.is_finite() && price > 0.0) {
        return Vec::new();
    }
    vec![signed_order(side, price, qty, false)]
}

fn merge_orders(side: BookSide, mut parts: Vec<(f64, f64)>, entry: bool) -> Vec<Order> {
    parts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (price, qty) in parts {
        if let Some(last) = merged.last_mut() {
            if (last.0 - price).abs() <= 1e-8 {
                last.1 += qty;
                continue;
            }
        }
        merged.push((price, qty));
    }
    merged
        .into_iter()
        .map(|(price, qty)| signed_order(side, price, qty, entry))
        .collect()
}

fn signed_order(side: BookSide, price: f64, qty: f64, entry: bool) -> Order {
    let long = is_long(side);
    let signed = if long == entry { qty } else { -qty };
    let order_type = match (long, entry) {
        (true, true) => OrderType::EntryUniversalGridLong,
        (true, false) => OrderType::CloseUniversalGridLong,
        (false, true) => OrderType::EntryUniversalGridShort,
        (false, false) => OrderType::CloseUniversalGridShort,
    };
    Order {
        qty: signed,
        price,
        order_type,
    }
}

/// Whether an expired gate on this side would actually unlock something.
///
/// Without this, a fully placed grid with every lot protected keeps asking to be
/// woken at the next gate opening just to do nothing.
fn side_has_pending_work(
    params: &UniversalGridParams,
    ledger: &GridLedger,
    side: BookSide,
    now_ms: u64,
) -> bool {
    let levels = level_count(params, side);
    if levels > 0 {
        let max_n = if params.max_active_entries <= 0.0 {
            levels as usize
        } else {
            params.max_active_entries as usize
        };
        let live_entries = ledger
            .intents
            .iter()
            .filter(|intent| {
                intent.kind == IntentKind::Entry
                    && intent.book_side == side
                    && intent.generation == ledger.generation
                    && !intent.cancel_requested
                    && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < intent_grace_ms(params, IntentKind::Entry))
            })
            .count();
        if live_entries < max_n {
            return true;
        }
    }
    let mut lots: Vec<&GridLot> = ledger
        .lots
        .iter()
        .filter(|lot| lot.book_side == side && lot.qty > QTY_EPS)
        .collect();
    if lots.is_empty() {
        return false;
    }
    lots.sort_by(|left, right| {
        if is_long(side) {
            left.tp_price
                .partial_cmp(&right.tp_price)
                .unwrap_or(std::cmp::Ordering::Equal)
        } else {
            right
                .tp_price
                .partial_cmp(&left.tp_price)
                .unwrap_or(std::cmp::Ordering::Equal)
        }
    });
    let slots = params.max_active_tp.max(0.0) as usize;
    lots.into_iter().take(slots).any(|lot| {
        !ledger.intents.iter().any(|intent| {
            intent.kind == IntentKind::Tp
                && intent.book_side == side
                && intent.lot_id == lot.id
                && !intent.cancel_requested
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < intent_grace_ms(params, IntentKind::Tp))
        })
    })
}

fn wakeup_ms(params: &UniversalGridParams, ledger: &GridLedger, now_ms: u64) -> Option<u64> {
    if ledger.phase != GridPhase::Running {
        return None;
    }
    let mut next: Option<u64> = None;
    let entry_cooldown_ms = (params.cooldown_seconds * 1000.0) as u64;
    let tp_cooldown_ms = (params.tp_cooldown_seconds * 1000.0) as u64;
    for side in active_sides(params) {
        if !side_has_pending_work(params, ledger, side, now_ms) {
            continue;
        }
        let (last_entry, last_tp) =
            if side == BookSide::Short && params.direction_mode == DirectionMode::Neutral {
                // Each side keeps its own gates; the short side must not sleep
                // through its own expiry because the long side is cooling down.
                (ledger.short_last_entry_ms, ledger.short_last_tp_ms)
            } else {
                (ledger.last_entry_ms, ledger.last_tp_ms)
            };
        for candidate in [
            last_entry.saturating_add(entry_cooldown_ms),
            last_tp.saturating_add(tp_cooldown_ms),
        ] {
            if candidate > now_ms {
                next = Some(next.map(|value| value.min(candidate)).unwrap_or(candidate));
            }
        }
    }
    let mut retry_buckets = vec![ledger.retry_not_before.as_slice()];
    if params.direction_mode == DirectionMode::Neutral {
        retry_buckets.push(ledger.short_retry_not_before.as_slice());
    }
    for bucket in retry_buckets {
        for (_, when) in bucket {
            if *when > now_ms {
                next = Some(next.map(|value| value.min(*when)).unwrap_or(*when));
            }
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange() -> ExchangeParams {
        ExchangeParams {
            qty_step: 0.001,
            price_step: 0.1,
            min_qty: 0.001,
            min_cost: 0.1,
            c_mult: 1.0,
            maker_fee: 0.0,
            taker_fee: 0.0,
        }
    }

    fn long_params() -> UniversalGridParams {
        UniversalGridParams {
            direction_mode: DirectionMode::Long,
            levels_down: 10.0,
            levels_up: 0.0,
            anchor_mode: AnchorMode::Manual,
            manual_anchor_price: 100.0,
            spacing_type: SpacingType::FixedPrice,
            spacing_value: 1.0,
            qty_rule: QtyRule::FixedQuantity,
            qty_value: 1.0,
            qty_multiplier: 1.0,
            tp_grids: 1.0,
            max_active_tp: 1.0,
            tp_cooldown_seconds: 60.0,
            max_active_entries: 3.0,
            cooldown_seconds: 300.0,
            reject_backoff_seconds: 1.0,
            move_mode: MoveMode::Fixed,
            move_trigger_grids: 0.0,
            max_position_qty: 0.0,
            max_notional: 0.0,
            stop_type: StopType::None,
            stop_loss_down_value: 0.0,
            stop_loss_up_value: 0.0,
            take_profit_pct: 0.0,
            stop_loss_pct: 0.0,
            timeout_seconds: 0.0,
            carried_mode: CarriedMode::None,
            carried_tp_price: 0.0,
            fee_rate: 0.0,
            ema_gate_mode: EmaGateMode::Disabled,
            ema_span_0: 0.0,
            ema_span_1: 0.0,
            initial_ema_dist: 0.0,
            snapshot_grace_ms: DEFAULT_SNAPSHOT_GRACE_MS,
        }
    }

    fn book(bid: f64, ask: f64) -> OrderBook {
        OrderBook { bid, ask }
    }

    fn drive(
        params: &UniversalGridParams,
        ledger: GridLedger,
        now_ms: u64,
        bid: f64,
        ask: f64,
        position: f64,
        fills: &[GridFill],
        open: &[GridOpenOrder],
        wants_entries: bool,
    ) -> GridUpdate {
        drive_side(
            params,
            ledger,
            now_ms,
            bid,
            ask,
            position,
            0.0,
            fills,
            open,
            wants_entries,
            BookSide::Long,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_with_balance(
        params: &UniversalGridParams,
        ledger: GridLedger,
        now_ms: u64,
        bid: f64,
        ask: f64,
        balance: f64,
        position: f64,
        fills: &[GridFill],
        open: &[GridOpenOrder],
        wants_entries: bool,
    ) -> GridUpdate {
        step(
            params,
            &exchange(),
            &book(bid, ask),
            balance,
            position,
            0.0,
            now_ms,
            fills,
            open,
            ledger,
            wants_entries,
            true,
            EMABands::default(),
            BookSide::Long,
        )
        .expect("step")
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_side(
        params: &UniversalGridParams,
        ledger: GridLedger,
        now_ms: u64,
        bid: f64,
        ask: f64,
        long_qty: f64,
        short_qty: f64,
        fills: &[GridFill],
        open: &[GridOpenOrder],
        wants_entries: bool,
        call_side: BookSide,
    ) -> GridUpdate {
        step(
            params,
            &exchange(),
            &book(bid, ask),
            10_000.0,
            long_qty,
            short_qty,
            now_ms,
            fills,
            open,
            ledger,
            wants_entries,
            true,
            EMABands::default(),
            call_side,
        )
        .expect("step")
    }

    fn opens_from(orders: &[Order]) -> Vec<GridOpenOrder> {
        orders
            .iter()
            .map(|order| GridOpenOrder {
                price: order.price,
                qty: order.qty.abs(),
                is_entry: order.order_type.is_entry(),
                book_side: if order.order_type.is_long() { BookSide::Long } else { BookSide::Short },
            })
            .collect()
    }

    #[test]
    fn startup_places_nearest_three_buys() {
        let update = drive(&long_params(), GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let mut prices: Vec<_> = update.ledger.intents.iter().map(|intent| intent.price).collect();
        prices.sort_by(|a, b| b.partial_cmp(a).unwrap());
        assert_eq!(prices, vec![99.0, 98.0, 97.0]);
        assert!(update.ledger.entry_burst == false);
    }

    #[test]
    fn deep_drop_fills_one_batch_then_rate_limits() {
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let _open = opens_from(&{
            let mut orders = Vec::new();
            for intent in &started.ledger.intents {
                orders.push(signed_order(BookSide::Long, intent.price, intent.qty, true));
            }
            orders
        });
        let fills = vec![
            GridFill { trade_id: "a".into(), timestamp_ms: 1_000, price: 99.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridFill { trade_id: "b".into(), timestamp_ms: 1_000, price: 98.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridFill { trade_id: "c".into(), timestamp_ms: 1_000, price: 97.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
        ];
        let filled = drive(&params, started.ledger, 20_000, 89.9, 90.1, 3.0, &fills, &[], true);
        assert_eq!(filled.ledger.lots.len(), 3);
        let tps: Vec<_> = filled.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Tp).map(|intent| intent.price).collect();
        assert_eq!(tps, vec![98.0]);
        let entries: Vec<_> = filled.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Entry).map(|intent| intent.price).collect();
        assert!(entries.is_empty() || entries == vec![90.0]);
        // Gate opened at t=0, so 20s is still inside the 300s entry cooldown.
        assert!(filled.ledger.intents.iter().all(|intent| intent.kind == IntentKind::Tp));
        let later = drive(&params, filled.ledger, 300_000, 89.9, 90.1, 3.0, &[], &[], true);
        let new_entries: Vec<_> = later.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Entry).map(|intent| intent.price).collect();
        assert_eq!(new_entries, vec![90.0]);
    }

    #[test]
    fn take_profit_waits_for_gate_after_the_near_fill() {
        let mut params = long_params();
        params.max_active_entries = 10.0;
        params.cooldown_seconds = 0.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let fills: Vec<_> = [99.0, 98.0, 97.0]
            .into_iter()
            .enumerate()
            .map(|(index, price)| GridFill {
                trade_id: format!("e{index}"),
                timestamp_ms: 0,
                price,
                qty: 1.0,
                is_entry: true,
                book_side: BookSide::Long,
            })
            .collect();
        let held = drive(&params, started.ledger, 15_000, 110.0, 110.2, 3.0, &fills, &[], true);
        assert_eq!(held.ledger.lots.len(), 3);
        assert_eq!(
            held.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Tp).count(),
            1
        );
        let tp = held.ledger.intents.iter().find(|intent| intent.kind == IntentKind::Tp).unwrap();
        let close_fill = [GridFill {
            trade_id: "tp".into(),
            timestamp_ms: 10_000,
            price: tp.price,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let after = drive(&params, held.ledger, 20_000, 110.0, 110.2, 2.0, &close_fill, &[], true);
        assert_eq!(after.ledger.lots.len(), 2);
        assert_eq!(
            after.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Tp).count(),
            0
        );
        let resumed = drive(&params, after.ledger, 15_000 + 60_000, 110.0, 110.2, 2.0, &[], &[], true);
        assert_eq!(
            resumed.ledger.intents.iter().filter(|intent| intent.kind == IntentKind::Tp).count(),
            1
        );
    }

    #[test]
    fn take_profit_replacement_places_the_near_order_before_cancelling_the_far_one() {
        // Spec §5.3: the incoming take-profit goes out first; the displaced one
        // is only cancelled once the replacement is confirmed resting. The far
        // order must therefore stay in the ideal set for one beat, otherwise the
        // position is naked between the cancel and the new placement.
        let mut params = long_params();
        params.max_active_entries = 10.0;
        params.cooldown_seconds = 0.0;
        params.tp_cooldown_seconds = 0.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let resting_entries = opens_from(&started.entries);

        let near_entry = vec![GridFill {
            trade_id: "e99".into(),
            timestamp_ms: 1_000,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let open_after_near: Vec<GridOpenOrder> = resting_entries
            .iter()
            .filter(|order| (order.price - 99.0).abs() > 1e-9)
            .cloned()
            .collect();
        let one_lot = drive(&params, started.ledger, 2_000, 100.0, 100.2, 1.0, &near_entry, &open_after_near, true);
        assert_eq!(one_lot.ledger.lots.len(), 1);
        let far_tp = one_lot.ledger.lots[0].tp_price;
        assert!((far_tp - 100.0).abs() < 1e-9);
        let mut open_with_far_tp = open_after_near.clone();
        open_with_far_tp.push(GridOpenOrder {
            price: far_tp,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        });

        let deeper_entry = vec![GridFill {
            trade_id: "e98".into(),
            timestamp_ms: 3_000,
            price: 98.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let two_lots = drive(&params, one_lot.ledger, 4_000, 100.0, 100.2, 2.0, &deeper_entry, &open_with_far_tp, true);
        assert_eq!(two_lots.ledger.lots.len(), 2);
        let near_tp = two_lots.ledger.lots.iter().map(|lot| lot.tp_price).fold(f64::MAX, f64::min);
        assert!((near_tp - 99.0).abs() < 1e-9);
        let mut placed: Vec<f64> = two_lots.closes.iter().map(|order| order.price).collect();
        placed.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(
            placed,
            vec![near_tp, far_tp],
            "the displaced take-profit must stay resting until the replacement is seen"
        );

        let mut open_both = open_with_far_tp.clone();
        open_both.push(GridOpenOrder {
            price: near_tp,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        });
        let settled = drive(&params, two_lots.ledger, 5_000, 100.0, 100.2, 2.0, &[], &open_both, true);
        let settled_prices: Vec<f64> = settled.closes.iter().map(|order| order.price).collect();
        assert_eq!(settled_prices, vec![near_tp]);
        let far_intent = settled
            .ledger
            .intents
            .iter()
            .find(|intent| intent.kind == IntentKind::Tp && (intent.price - far_tp).abs() < 1e-9);
        assert!(
            far_intent.map(|intent| intent.cancel_requested).unwrap_or(true),
            "the far take-profit is cancelled only after the near one is confirmed"
        );
    }

    #[test]
    fn entry_replacement_starts_one_cancel_at_a_time() {
        let mut params = long_params();
        params.levels_down = 6.0;
        params.max_active_entries = 3.0;
        params.cooldown_seconds = 0.0;
        // Three entries parked far below the anchor.
        let started = drive(&params, GridLedger::default(), 0, 96.4, 96.5, 0.0, &[], &[], true);
        let resting: Vec<GridOpenOrder> = started
            .ledger
            .intents
            .iter()
            .map(|intent| GridOpenOrder {
                price: intent.price,
                qty: intent.qty,
                is_entry: true,
                book_side: BookSide::Long,
            })
            .collect();
        assert_eq!(resting.len(), 3);
        // Price jumps back above the anchor, so three nearer levels open up at
        // once. Only one may be swapped per step: the other two would be
        // cancels the exchange has not acted on yet, and their orders are still
        // resting on top of `max_active_entries`.
        let update = drive(&params, started.ledger, 1_000, 99.4, 99.5, 0.0, &[], &resting, true);
        let cancelled = update
            .ledger
            .intents
            .iter()
            .filter(|intent| intent.cancel_requested)
            .count();
        assert_eq!(cancelled, 1, "only one entry cancel may be in flight");
        let near = update
            .entries
            .iter()
            .filter(|order| (order.price - 99.0).abs() < 1e-9)
            .count();
        assert_eq!(near, 1, "the freed slot goes to the nearest level, once");
    }

    #[test]
    fn percent_style_trigger_is_rejected_as_a_fraction() {
        let mut params = long_params();
        params.take_profit_pct = 5.0;
        assert!(
            validate_arithmetic(&params).is_err(),
            "`5` means 500%, not 5%; the config must be rejected"
        );
        params.take_profit_pct = 0.05;
        params.stop_loss_pct = 0.02;
        assert!(validate_arithmetic(&params).is_ok());
        params.stop_loss_pct = 2.0;
        assert!(validate_arithmetic(&params).is_err());
    }

    #[test]
    fn parameter_change_halts_and_names_the_field() {
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(started.ledger.phase, GridPhase::Running);
        let mut changed = params;
        changed.spacing_value = 2.0;
        let update = drive(&changed, started.ledger, 60_000, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Halted);
        assert!(
            update.ledger.halt_reason.contains("spacing_value"),
            "halt reason should name the changed field, got {}",
            update.ledger.halt_reason
        );
    }

    #[test]
    fn cooldown_change_does_not_halt() {
        // Cooldowns only throttle placement, so they stay editable in place.
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let mut changed = params;
        changed.cooldown_seconds = 30.0;
        changed.tp_cooldown_seconds = 15.0;
        changed.reject_backoff_seconds = 5.0;
        let update = drive(&changed, started.ledger, 60_000, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Running);
    }

    #[test]
    fn position_cap_blocks_then_releases_after_close() {
        let mut params = long_params();
        params.max_active_entries = 10.0;
        params.cooldown_seconds = 0.0;
        params.max_position_qty = 2.0;
        params.tp_cooldown_seconds = 0.0;
        params.max_active_tp = 10.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(started.ledger.intents.len(), 2);
        let _open = opens_from(&[
            signed_order(BookSide::Long, 99.0, 1.0, true),
            signed_order(BookSide::Long, 98.0, 1.0, true),
        ]);
        let fills = vec![
            GridFill { trade_id: "1".into(), timestamp_ms: 1, price: 99.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridFill { trade_id: "2".into(), timestamp_ms: 1, price: 98.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
        ];
        let full = drive(&params, started.ledger, 20_000, 100.0, 100.2, 2.0, &fills, &[], true);
        assert_eq!(full.ledger.lots.len(), 2);
        assert!(full.ledger.intents.iter().all(|intent| intent.kind == IntentKind::Tp));
        let tp = full.ledger.intents[0].price;
        let closed = drive(
            &params,
            full.ledger,
            30_000,
            100.0,
            100.2,
            1.0,
            &[GridFill { trade_id: "c".into(), timestamp_ms: 30_000, price: tp, qty: 1.0, is_entry: false, book_side: BookSide::Long }],
            &[],
            true,
        );
        assert_eq!(closed.ledger.lots.len(), 1);
        assert!(closed.ledger.intents.iter().any(|intent| intent.kind == IntentKind::Entry));
    }

    #[test]
    fn follow_moves_once_by_whole_grids() {
        let mut params = long_params();
        params.move_mode = MoveMode::Follow;
        params.max_active_entries = 1.0;
        let started = drive(&params, GridLedger::default(), 0, 99.8, 100.0, 0.0, &[], &[], true);
        assert_eq!(started.ledger.generation, 1);
        let moved = drive(&params, started.ledger, 1_000, 109.9, 110.1, 0.0, &[], &[], true);
        assert!((moved.ledger.anchor - 110.0).abs() < 1e-6);
        assert_eq!(moved.ledger.generation, 2);
    }

    #[test]
    fn reset_keeps_old_take_profit() {
        let mut params = long_params();
        params.move_mode = MoveMode::Reset;
        params.levels_down = 2.0;
        params.max_active_entries = 2.0;
        params.cooldown_seconds = 0.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let open = opens_from(&[signed_order(BookSide::Long, 99.0, 1.0, true)]);
        let filled = drive(
            &params,
            started.ledger,
            20_000,
            99.5,
            99.7,
            1.0,
            &[GridFill { trade_id: "e".into(), timestamp_ms: 20_000, price: 99.0, qty: 1.0, is_entry: true, book_side: BookSide::Long }],
            &open,
            true,
        );
        let old_tp = filled.ledger.lots[0].tp_price;
        let reset = drive(&params, filled.ledger, 40_000, 96.0, 96.2, 1.0, &[], &[], true);
        assert!(reset.ledger.generation > 1);
        assert_eq!(reset.ledger.lots[0].tp_price, old_tp);
        assert!((reset.ledger.anchor - 96.1).abs() < 0.2);
    }

    #[test]
    fn new_generation_failure_halts_without_moving_the_anchor() {
        let mut params = long_params();
        params.move_mode = MoveMode::Follow;
        params.spacing_type = SpacingType::FixedPct;
        params.spacing_value = 0.0000001;
        params.manual_anchor_price = 100.0;
        let err = validate_lines(&params, &exchange(), 100.0, 10_000.0);
        assert!(err.is_err());
    }

    #[test]
    fn neutral_lays_both_sides_from_one_anchor() {
        let mut params = long_params();
        params.direction_mode = DirectionMode::Neutral;
        params.levels_down = 2.0;
        params.levels_up = 2.0;
        params.max_active_entries = 2.0;
        params.cooldown_seconds = 0.0;
        let update = drive(&params, GridLedger::default(), 0, 99.8, 100.2, 0.0, &[], &[], true);
        let buys: Vec<_> = update.ledger.intents.iter().filter(|intent| intent.book_side == BookSide::Long).map(|intent| intent.price).collect();
        let sells: Vec<_> = update.ledger.intents.iter().filter(|intent| intent.book_side == BookSide::Short).map(|intent| intent.price).collect();
        assert_eq!(buys, vec![99.0, 98.0]);
        assert_eq!(sells, vec![101.0, 102.0]);
        assert!(update.entries.iter().all(|order| order.order_type.is_long()));
        assert!(update.closes.is_empty());
    }

    #[test]
    fn single_tp_places_one_manual_close_outside_the_slot_limit() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        params.max_active_tp = 1.0;
        params.max_active_entries = 1.0;
        let update = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 2.0, &[], &[], true);
        assert!((update.ledger.carried_qty - 2.0).abs() < 1e-9);
        assert!(update.closes.iter().any(|order| (order.price - 110.0).abs() < 1e-9 && (order.qty + 2.0).abs() < 1e-9));
        assert!(update.ledger.realized_pnl.abs() < 1e-9);
        let filled = drive(
            &params,
            update.ledger,
            20_000,
            110.0,
            110.2,
            0.0,
            &[GridFill { trade_id: "carry".into(), timestamp_ms: 20_000, price: 110.0, qty: 2.0, is_entry: false, book_side: BookSide::Long }],
            &[],
            true,
        );
        assert!(filled.ledger.carried_qty < 1e-9);
        assert!(filled.ledger.realized_pnl.abs() < 1e-9);
        assert_ne!(filled.ledger.phase, GridPhase::Halted);
    }

    #[test]
    fn single_tp_rejects_the_opposite_net_position() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        let err = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            1.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            EMABands::default(),
            BookSide::Long,
        );
        assert!(err.is_err());
    }

    #[test]
    fn single_tp_short_mode_rejects_net_long_at_startup() {
        let mut params = long_params();
        params.direction_mode = DirectionMode::Short;
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 90.0;
        let err = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            1.0,
            0.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            EMABands::default(),
            BookSide::Short,
        );
        assert!(
            err.is_err(),
            "short mode must refuse a net long carried position at startup"
        );
    }

    #[test]
    fn single_tp_with_both_legs_halts_on_the_first_tick() {
        // Both legs present nets to zero, so `reject_new_instance` lets startup
        // through. The single-side branch still takes the *gross* enabled-side
        // quantity, and the two-sided consistency check then trips on the other
        // leg. This pins the accepted behaviour: halt once the mismatch
        // grace expires, not a silent ignore. Spec section 10 item 6 only
        // demands a startup rejection for a net position against the mode.
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        let update = drive_side(
            &params,
            GridLedger::default(),
            0,
            100.0,
            100.2,
            1.0,
            1.0,
            &[],
            &[],
            false,
            BookSide::Long,
        );
        assert_eq!(
            update.ledger.phase,
            GridPhase::Running,
            "the first reading only opens the mismatch grace window"
        );
        let settled = drive_side(
            &params,
            update.ledger,
            20_000,
            100.0,
            100.2,
            1.0,
            1.0,
            &[],
            &[],
            false,
            BookSide::Long,
        );
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
        assert_eq!(settled.ledger.halt_reason, "position_mismatch");
    }

    #[test]
    fn same_take_profit_prices_merge() {
        let _params = long_params();
        let orders = merge_orders(BookSide::Long, vec![(98.0, 1.0), (98.0, 1.0)], false);
        assert_eq!(orders.len(), 1);
        assert!((orders[0].qty + 2.0).abs() < 1e-9);
    }

    #[test]
    fn position_mismatch_halts() {
        let params = long_params();
        let update = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 5.0, &[], &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Running);
        let settled = drive(
            &params,
            update.ledger,
            20_000,
            100.0,
            100.2,
            5.0,
            &[],
            &[],
            true,
        );
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
        assert_eq!(settled.ledger.halt_reason, "position_mismatch");
    }

    // --- Regression tests for review P1 findings (added before the fix; these
    // encode the desired contract and are expected to fail on the old code). ---

    #[test]
    fn mismatch_halt_flattens_only_the_real_position() {
        // The ledger says 3.0 long, the account holds 1.0. `check_position_consistency`
        // halts, and the same tick's exit trigger moves the ledger to Closing. The
        // flatten must be capped at the real position: sending 3.0 would be
        // rejected by the Python validator as an over-close (a crash loop), and
        // sending nothing would leave the position behind.
        let mut params = long_params();
        params.timeout_seconds = 1.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 1_000.0;
        // Pretend this disagreement has been visible for a while: the grace
        // window only exists for a fill the host has not booked yet, and this
        // test is about what the halt does once it fires.
        ledger.mismatch_since_ms = 1;
        ledger.lots = vec![
            GridLot {
                id: 1,
                qty: 1.5,
                entry_price: 99.0,
                tp_price: 100.0,
                generation: 1,
                level: 1,
                book_side: BookSide::Long,
            },
            GridLot {
                id: 2,
                qty: 1.5,
                entry_price: 98.0,
                tp_price: 99.0,
                generation: 1,
                level: 2,
                book_side: BookSide::Long,
            },
        ];
        let update = drive(&params, ledger, 20_000, 99.0, 99.1, 1.0, &[], &[], false);
        assert_eq!(update.ledger.phase, GridPhase::Closing);
        assert_eq!(
            update.ledger.halt_reason, "position_mismatch",
            "the original halt reason must survive the exit transition"
        );
        let closes: Vec<_> = update
            .closes
            .iter()
            .filter(|order| order.order_type == OrderType::CloseUniversalGridLong)
            .collect();
        assert_eq!(closes.len(), 1);
        assert!(
            (closes[0].qty.abs() - 1.0).abs() < 1e-9,
            "flatten qty {} must equal the real position, not the ledger total",
            closes[0].qty
        );
    }

    #[test]
    fn price_improved_entry_fill_is_credited_and_spawns_lot() {
        // GTC entry at 99 crosses the book after placement and fills at 90.1.
        // Spec section 12: the fill price is recorded into the lot.
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let fills = vec![GridFill {
            trade_id: "improved-entry".into(),
            timestamp_ms: 1_000,
            price: 90.1,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let open = vec![
            GridOpenOrder { price: 98.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridOpenOrder { price: 97.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
        ];
        let update = drive(&params, started.ledger, 1_000, 90.0, 90.2, 1.0, &fills, &open, true);
        assert_eq!(update.ledger.phase, GridPhase::Running);
        assert_eq!(update.ledger.lots.len(), 1);
        assert!((update.ledger.lots[0].entry_price - 90.1).abs() < 1e-9);
        assert!((update.ledger.lots[0].qty - 1.0).abs() < 1e-9);
    }

    #[test]
    fn price_improved_take_profit_fill_reduces_lot_without_halting() {
        // TP limit at 100 is already crossed when submitted and fills at 105.
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let entry_fill = vec![GridFill {
            trade_id: "e1".into(),
            timestamp_ms: 1_000,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let filled = drive(&params, started.ledger, 20_000, 100.0, 100.2, 1.0, &entry_fill, &[], true);
        assert_eq!(filled.ledger.lots.len(), 1);
        assert!((filled.ledger.lots[0].tp_price - 100.0).abs() < 1e-9);
        let tp_fill = vec![GridFill {
            trade_id: "tp-improved".into(),
            timestamp_ms: 40_000,
            price: 105.0,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let closed = drive(&params, filled.ledger, 40_000, 104.0, 104.2, 0.0, &tp_fill, &[], true);
        assert_eq!(closed.ledger.phase, GridPhase::Running);
        assert!(closed.ledger.lots.is_empty());
    }

    #[test]
    fn carried_partial_take_profit_fill_updates_carried_qty() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 2.0, &[], &[], true);
        assert!((started.ledger.carried_qty - 2.0).abs() < 1e-9);
        let fill = vec![GridFill {
            trade_id: "carry-partial".into(),
            timestamp_ms: 20_000,
            price: 110.0,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let open = vec![GridOpenOrder {
            price: 110.0,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let update = drive(&params, started.ledger, 20_000, 100.0, 100.2, 1.0, &fill, &open, true);
        assert_ne!(update.ledger.phase, GridPhase::Halted);
        assert!((update.ledger.carried_qty - 1.0).abs() < 1e-9);
    }

    #[test]
    fn fill_spanning_carried_and_lot_take_profits_reduces_both() {
        // One sell ticket covers the carried take-profit (110) and a grid lot
        // take-profit (100). The lot must still be reduced by its share, or the
        // ledger would keep a phantom lot after the position is flat.
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        params.max_active_tp = 2.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 2.0, &[], &[], true);
        assert!((started.ledger.carried_qty - 2.0).abs() < 1e-9);

        let entry_fill = vec![GridFill {
            trade_id: "mixed-entry".into(),
            timestamp_ms: 10_000,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let filled = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            3.0,
            &entry_fill,
            &[],
            true,
        );
        assert_eq!(filled.ledger.lots.len(), 1);
        assert!((filled.ledger.lots[0].tp_price - 100.0).abs() < 1e-9);

        let tp_fill = vec![GridFill {
            trade_id: "mixed-tp".into(),
            timestamp_ms: 40_000,
            price: 110.0,
            qty: 3.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let flat = drive(&params, filled.ledger, 40_000, 110.0, 110.2, 0.0, &tp_fill, &[], true);
        assert_ne!(flat.ledger.phase, GridPhase::Halted);
        assert!(flat.ledger.lots.is_empty());
        assert!(flat.ledger.carried_qty.abs() < 1e-9);
        assert!((flat.ledger.realized_pnl - 11.0).abs() < 1e-9);
    }

    #[test]
    fn closing_flatten_fill_clears_carried_position() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        params.timeout_seconds = 10.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 2.0, &[], &[], true);
        let mut resting = opens_from(&started.entries);
        resting.push(GridOpenOrder {
            price: 110.0,
            qty: 2.0,
            is_entry: false,
            book_side: BookSide::Long,
        });
        let closing = drive(&params, started.ledger, 20_000, 95.0, 95.2, 2.0, &[], &resting, true);
        assert_eq!(closing.ledger.phase, GridPhase::Closing);
        let fill = vec![GridFill {
            trade_id: "flatten".into(),
            timestamp_ms: 30_000,
            price: 95.0,
            qty: 2.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let done = drive(&params, closing.ledger, 30_000, 95.0, 95.2, 0.0, &fill, &[], true);
        assert_ne!(done.ledger.phase, GridPhase::Halted);
        assert!((done.ledger.carried_qty).abs() < 1e-9);
        assert_eq!(done.ledger.phase, GridPhase::Stopped);
    }

    #[test]
    fn partially_filled_entry_outputs_remaining_qty_only() {
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let fill = vec![GridFill {
            trade_id: "partial".into(),
            timestamp_ms: 20_000,
            price: 99.0,
            qty: 0.4,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let open = vec![
            GridOpenOrder { price: 99.0, qty: 0.6, is_entry: true, book_side: BookSide::Long },
            GridOpenOrder { price: 98.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridOpenOrder { price: 97.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
        ];
        let update = drive(&params, started.ledger, 20_000, 100.0, 100.2, 0.4, &fill, &open, true);
        let order = update
            .entries
            .iter()
            .find(|order| (order.price - 99.0).abs() < 1e-9)
            .expect("entry order at 99 still planned");
        assert!((order.qty - 0.6).abs() < 1e-9, "expected remaining qty 0.6, got {}", order.qty);
    }

    #[test]
    fn halted_still_honors_close_all_exit_triggers() {
        // Spec section 7: close_all exits remain reachable from the blocked state.
        let mut params = long_params();
        params.timeout_seconds = 10.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.phase = GridPhase::Halted;
        ledger.halt_reason = "validation".into();
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        let update = drive(&params, ledger, 20_000, 100.0, 100.2, 1.0, &[], &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Closing);
    }

    #[test]
    fn stopped_with_open_position_is_not_silent() {
        let params = long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.equity_snapshot = 10_000.0;
        ledger.phase = GridPhase::Stopped;
        let update = drive(&params, ledger, 20_000, 100.0, 100.2, 1.0, &[], &[], true);
        assert_ne!(update.ledger.phase, GridPhase::Stopped);
    }

    #[test]
    fn opposite_side_position_halts_in_none_mode() {
        // Long mode with carried_mode=none must not silently ignore a short position.
        let params = long_params();
        let update = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            1.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            EMABands::default(),
            BookSide::Long,
        )
        .expect("step");
        assert_eq!(
            update.ledger.phase,
            GridPhase::Running,
            "the first reading only opens the mismatch grace window"
        );
        let settled = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            1.0,
            20_000,
            &[],
            &[],
            update.ledger,
            true,
            true,
            EMABands::default(),
            BookSide::Long,
        )
        .expect("step");
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
    }

    #[test]
    fn seen_trade_id_is_never_reapplied_after_cap_eviction() {
        let params = long_params();
        let mut ledger = GridLedger::default();
        let history: Vec<GridFill> = (0..2_049usize)
            .map(|i| GridFill {
                trade_id: format!("t{i}"),
                timestamp_ms: 0,
                price: 50.0,
                qty: 1.0,
                is_entry: true,
                book_side: BookSide::Long,
            })
            .collect();
        apply_fills(&params, &mut ledger, &history, exchange().price_step);
        ledger.intents = vec![GridIntent {
            kind: IntentKind::Entry,
            level: 1,
            lot_id: 0,
            price: 99.0,
            qty: 1.0,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: 0,
            generation: 1,
            spacing: 1.0,
            cancel_requested: false,
            seen: false,
            book_side: BookSide::Long,
            carried: false,
        }];
        let replay = vec![GridFill {
            trade_id: "t0".into(),
            timestamp_ms: 0,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        apply_fills(&params, &mut ledger, &replay, exchange().price_step);
        assert!(
            ledger.intents[0].filled_qty.abs() < 1e-9,
            "evicted trade id must never be applied again"
        );
    }

    // --- Additional coverage added with the fixes. ---

    #[test]
    fn legacy_state_without_timestamps_keeps_id_alignment() {
        // An older build persisted only `seen_trade_ids`. Loading that file
        // leaves `seen_trade_ms` empty, and the first new fill must line up with
        // the last id rather than index 0. Misalignment pushes `seen_floor_ms`
        // to the newest timestamp on eviction, so the next real fill looks like
        // a replay and is dropped.
        let mut ledger = GridLedger::default();
        ledger.seen_trade_ids = (0..SEEN_TRADE_CAP)
            .map(|i| format!("old{i}"))
            .collect();
        assert!(ledger.seen_trade_ms.is_empty());

        assert!(remember_trade(&mut ledger, "new", 5_000));
        assert_eq!(ledger.seen_trade_ms.len(), ledger.seen_trade_ids.len());
        assert_eq!(*ledger.seen_trade_ms.last().unwrap(), 5_000);
        assert!(
            ledger.seen_floor_ms <= 1,
            "legacy ids have no timestamps, so the floor must stay at the bottom"
        );

        // A fill that is older than the just-seen one but still newer than the
        // floor has to be accepted. The broken ordering rejected it.
        assert!(
            remember_trade(&mut ledger, "real", 4_000),
            "a genuine fill must not be mistaken for a replay"
        );
    }

    #[test]
    fn neutral_long_and_short_calls_produce_identical_ledgers() {
        let mut params = long_params();
        params.direction_mode = DirectionMode::Neutral;
        params.levels_down = 2.0;
        params.levels_up = 2.0;
        params.max_active_entries = 2.0;
        params.cooldown_seconds = 0.0;
        let long_fill = GridFill {
            trade_id: "buy".into(),
            timestamp_ms: 5_000,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        };
        let short_fill = GridFill {
            trade_id: "sell".into(),
            timestamp_ms: 5_000,
            price: 101.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Short,
        };
        let open = vec![
            GridOpenOrder { price: 98.0, qty: 1.0, is_entry: true, book_side: BookSide::Long },
            GridOpenOrder { price: 102.0, qty: 1.0, is_entry: true, book_side: BookSide::Short },
        ];
        let base = drive_side(
            &params,
            GridLedger::default(),
            0,
            99.9,
            100.1,
            0.0,
            0.0,
            &[],
            &[],
            true,
            BookSide::Long,
        );
        // The two calls receive the same events in opposite concatenation order,
        // exactly like `run_request` tags grid/other fills per side.
        let long_call = drive_side(
            &params,
            base.ledger.clone(),
            20_000,
            99.9,
            100.1,
            1.0,
            1.0,
            &[long_fill.clone(), short_fill.clone()],
            &open,
            true,
            BookSide::Long,
        );
        let short_call = drive_side(
            &params,
            base.ledger,
            20_000,
            99.9,
            100.1,
            1.0,
            1.0,
            &[short_fill, long_fill],
            &open,
            true,
            BookSide::Short,
        );
        assert_eq!(long_call.ledger, short_call.ledger);
        assert_eq!(long_call.ledger.lots.len(), 2);
        assert!(long_call.entries.iter().all(|order| order.order_type.is_long()));
        assert!(short_call.entries.iter().all(|order| !order.order_type.is_long()));
        assert!(short_call.closes.iter().all(|order| !order.order_type.is_long()));
    }

    #[test]
    fn closing_absorbs_late_entry_fill_and_flattens_it() {
        let mut params = long_params();
        params.timeout_seconds = 10.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let resting = opens_from(&started.entries);
        let closing = drive(&params, started.ledger, 20_000, 100.0, 100.2, 0.0, &[], &resting, true);
        assert_eq!(closing.ledger.phase, GridPhase::Closing);
        // The cancel is not confirmed yet and one entry trades in the window.
        let late = vec![GridFill {
            trade_id: "late".into(),
            timestamp_ms: 21_000,
            price: 99.0,
            qty: 1.0,
            is_entry: true,
            book_side: BookSide::Long,
        }];
        let absorbed = drive(&params, closing.ledger, 21_000, 99.9, 100.1, 1.0, &late, &resting, true);
        assert_eq!(absorbed.ledger.phase, GridPhase::Closing);
        assert_eq!(absorbed.ledger.lots.len(), 1);
        assert!(
            absorbed.closes.iter().any(|order| (order.qty + 1.0).abs() < 1e-9),
            "the late lot must be included in the flatten order"
        );
        let done = drive(
            &params,
            absorbed.ledger,
            30_000,
            99.9,
            100.1,
            0.0,
            &[GridFill {
                trade_id: "flatten".into(),
                timestamp_ms: 30_000,
                price: 99.9,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(done.ledger.phase, GridPhase::Stopped);
        assert!(done.ledger.lots.is_empty());
    }

    #[test]
    fn improved_fills_are_assigned_to_the_most_aggressive_intents() {
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let fills = vec![
            GridFill {
                trade_id: "gap-1".into(),
                timestamp_ms: 1_000,
                price: 90.1,
                qty: 1.0,
                is_entry: true,
                book_side: BookSide::Long,
            },
            GridFill {
                trade_id: "gap-2".into(),
                timestamp_ms: 1_000,
                price: 90.1,
                qty: 1.0,
                is_entry: true,
                book_side: BookSide::Long,
            },
        ];
        let update = drive(&params, started.ledger, 1_000, 90.0, 90.2, 2.0, &fills, &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Running);
        assert_eq!(update.ledger.lots.len(), 2);
        let mut levels: Vec<u32> = update.ledger.lots.iter().map(|lot| lot.level).collect();
        levels.sort_unstable();
        assert_eq!(levels, vec![1, 2], "the two nearest levels must be the ones credited");
        assert!(update
            .ledger
            .lots
            .iter()
            .all(|lot| (lot.entry_price - 90.1).abs() < 1e-9));
    }

    #[test]
    fn carried_partial_take_profit_outputs_remaining_qty() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::SingleTp;
        params.carried_tp_price = 110.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 2.0, &[], &[], true);
        let open = vec![GridOpenOrder {
            price: 110.0,
            qty: 1.0,
            is_entry: false,
            book_side: BookSide::Long,
        }];
        let update = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            1.0,
            &[GridFill {
                trade_id: "carry-half".into(),
                timestamp_ms: 20_000,
                price: 110.0,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &open,
            true,
        );
        assert_ne!(update.ledger.phase, GridPhase::Halted);
        let order = update
            .closes
            .iter()
            .find(|order| (order.price - 110.0).abs() < 1e-9)
            .expect("carried take-profit still planned");
        assert!(
            (order.qty + 1.0).abs() < 1e-9,
            "remaining carried qty must be 1.0, got {}",
            order.qty
        );
    }

    #[test]
    fn take_profit_fill_below_the_limit_is_not_credited() {
        // A manual close at a loss must not be silently booked as a grid
        // take-profit; the ledger cannot attribute it and must halt.
        let params = long_params();
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        let held = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            1.0,
            &[GridFill {
                trade_id: "entry".into(),
                timestamp_ms: 20_000,
                price: 99.0,
                qty: 1.0,
                is_entry: true,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(held.ledger.lots.len(), 1);
        let update = drive(
            &params,
            held.ledger,
            30_000,
            95.0,
            95.2,
            0.0,
            &[GridFill {
                trade_id: "manual".into(),
                timestamp_ms: 30_000,
                price: 95.0,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(
            update.ledger.phase,
            GridPhase::Running,
            "the first disagreement only opens the grace window for a late fill"
        );
        let settled = drive(&params, update.ledger, 46_000, 95.0, 95.2, 0.0, &[], &[], true);
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
        assert_eq!(settled.ledger.halt_reason, "position_mismatch");
    }

    #[test]
    fn late_take_profit_fill_clears_the_grace_window() {
        // The exchange reports flat before the host's fill cache holds the
        // take-profit. Cycle one sees a flat account next to an open lot;
        // cycle two books the fill. Halting on the first reading would park
        // the ledger in the terminal Halted state over a fill already on its
        // way, which is what a live run hit on 2026-12-13 18:23.
        let params = long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];

        let pending = drive(&params, ledger, 20_000, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(
            pending.ledger.phase,
            GridPhase::Running,
            "a flat account next to an open lot must not halt on the first read"
        );
        assert!(
            pending.entries.is_empty(),
            "no new entries on the mismatched leg during the grace window"
        );
        assert_eq!(pending.ledger.mismatch_since_ms, 20_000);

        let booked = drive(
            &params,
            pending.ledger,
            21_000,
            100.0,
            100.2,
            0.0,
            &[GridFill {
                trade_id: "late-tp".into(),
                timestamp_ms: 21_000,
                price: 100.0,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(booked.ledger.phase, GridPhase::Running);
        assert!(booked.ledger.lots.is_empty(), "the late fill closes the lot");
        assert_eq!(booked.ledger.mismatch_since_ms, 0);
    }

    #[test]
    fn surplus_position_gets_the_same_grace_then_halts() {
        // A venue position ahead of the ledger is an entry fill booked late
        // (e.g. two fills in one refresh cohort, one bookable) — the mirror
        // image of the late take-profit. It waits out the same bounded
        // window for the next fills fetch, then halts if it persists.
        let params = long_params();
        let update = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 5.0, &[], &[], true);
        assert_eq!(
            update.ledger.phase,
            GridPhase::Running,
            "first surplus reading only opens the grace window"
        );
        assert_eq!(update.ledger.mismatch_since_ms, 1);
        assert!(
            update.entries.is_empty(),
            "no new entries may be placed against an unseen surplus position"
        );
        let settled = drive(
            &params,
            update.ledger,
            20_000,
            100.0,
            100.2,
            5.0,
            &[],
            &[],
            true,
        );
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
        assert_eq!(settled.ledger.halt_reason, "position_mismatch");
    }

    #[test]
    fn mismatch_on_both_legs_shares_one_grace_window() {
        // Long leg deficit (flat venue, lot still open) and short leg
        // surplus (position never booked) in the same cycle: both legs are
        // checked (no early return skips the second), both wait out the
        // shared window, and the ledger halts when it expires.
        let params = long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        let update = drive_side(
            &params, ledger, 20_000, 100.0, 100.2, 0.0, 2.0, &[], &[], true, BookSide::Long,
        );
        assert_eq!(update.ledger.phase, GridPhase::Running);
        assert_eq!(update.ledger.mismatch_since_ms, 20_000);
        let settled = drive_side(
            &params,
            update.ledger,
            36_000,
            100.0,
            100.2,
            0.0,
            2.0,
            &[],
            &[],
            true,
            BookSide::Long,
        );
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
        assert_eq!(settled.ledger.halt_reason, "position_mismatch");
    }

    fn ledger_with_one_long_lot() -> GridLedger {
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        ledger
    }

    #[test]
    fn repeated_polls_inside_grace_keep_the_original_mismatch_start() {
        // Live cadence after the 2026-12-13 incident: the venue reports flat
        // for several cycles while the host's fill cache catches up. Every
        // poll must stay Running and must not restart the grace clock;
        // the fill landing just inside the window clears everything.
        let params = long_params();
        let mut ledger = ledger_with_one_long_lot();
        for now_ms in [20_000_u64, 22_000, 24_000, 26_000, 27_500] {
            let update = drive(&params, ledger, now_ms, 100.0, 100.2, 0.0, &[], &[], true);
            assert_eq!(
                update.ledger.phase,
                GridPhase::Running,
                "poll at {now_ms}ms must still be inside the grace window"
            );
            assert_eq!(update.ledger.mismatch_since_ms, 20_000);
            ledger = update.ledger;
        }
        let booked = drive(
            &params,
            ledger,
            27_900,
            100.0,
            100.2,
            0.0,
            &[GridFill {
                trade_id: "late-tp".into(),
                timestamp_ms: 27_900,
                price: 100.0,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(booked.ledger.phase, GridPhase::Running);
        assert!(booked.ledger.lots.is_empty());
        assert_eq!(booked.ledger.mismatch_since_ms, 0);
    }

    #[test]
    fn fill_arriving_after_grace_expiry_cannot_unhalt_the_ledger() {
        // The mirror image: no fill inside the window, so the check at
        // expiry halts. A fill booked afterwards still clears the lot (the
        // money really did move) but Halted is terminal by design.
        let params = long_params();
        let pending = drive(
            &params,
            ledger_with_one_long_lot(),
            20_000,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        assert_eq!(pending.ledger.phase, GridPhase::Running);
        let expired = drive(
            &params,
            pending.ledger,
            36_001,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        assert_eq!(expired.ledger.phase, GridPhase::Halted);
        assert_eq!(expired.ledger.halt_reason, "position_mismatch");
        let late = drive(
            &params,
            expired.ledger,
            37_000,
            100.0,
            100.2,
            0.0,
            &[GridFill {
                trade_id: "too-late-tp".into(),
                timestamp_ms: 37_000,
                price: 100.0,
                qty: 1.0,
                is_entry: false,
                book_side: BookSide::Long,
            }],
            &[],
            true,
        );
        assert_eq!(
            late.ledger.phase,
            GridPhase::Halted,
            "booking the fill after the halt must not resurrect the grid"
        );
        assert!(late.ledger.lots.is_empty(), "the fill itself still books");
    }

    #[test]
    fn mismatch_start_survives_restart_without_extending_the_window() {
        // The ledger is persisted every cycle, so a process restart inside
        // the grace window must resume the same deadline, not buy a fresh
        // MISMATCH_GRACE_MS from the restart instant.
        let params = long_params();
        let pending = drive(
            &params,
            ledger_with_one_long_lot(),
            20_000,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        let saved = serde_json::to_string(&pending.ledger).expect("serialise ledger");
        let restored: GridLedger = serde_json::from_str(&saved).expect("restore ledger");
        assert_eq!(restored.mismatch_since_ms, 20_000);
        assert_eq!(restored.phase, GridPhase::Running);

        let still_waiting = drive(
            &params, restored, 27_000, 100.0, 100.2, 0.0, &[], &[], true,
        );
        assert_eq!(still_waiting.ledger.phase, GridPhase::Running);
        let expired = drive(
            &params,
            still_waiting.ledger,
            36_500,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        assert_eq!(
            expired.ledger.phase,
            GridPhase::Halted,
            "16.5s after the original detection, restart or not, the window is over"
        );
    }

    fn burst_params(snapshot_grace_ms: u64) -> UniversalGridParams {
        let mut params = long_params();
        params.max_active_entries = 8.0;
        params.snapshot_grace_ms = snapshot_grace_ms;
        params
    }

    #[test]
    fn fresh_ledger_burst_survives_slow_submission_with_wide_grace() {
        // The 2026-12-13 first-start incident: the kernel places 8 entry
        // intents at once, but the live host serializes writes and admits
        // one create per wave (~2.5s), so 20s pass before the last order
        // reaches the venue and can appear in a snapshot. With the live
        // grace raised to 60s the intents must still be alive at t+20s:
        // nothing deleted, nothing parked behind the 300s cooldown.
        let params = burst_params(60_000);
        let started = drive(
            &params,
            GridLedger::default(),
            0,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        let placed = started
            .ledger
            .intents
            .iter()
            .filter(|intent| intent.kind == IntentKind::Entry)
            .count();
        assert_eq!(placed, 8, "fresh ledger must burst-place all entry slots");

        let settled = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        let surviving = settled
            .ledger
            .intents
            .iter()
            .filter(|intent| intent.kind == IntentKind::Entry)
            .count();
        assert_eq!(surviving, 8, "unseen intents inside the grace must be kept");
        assert!(
            settled.ledger.retry_not_before.is_empty(),
            "no level may be parked behind cooldown, got {:?}",
            settled.ledger.retry_not_before
        );
        assert!(settled.ledger.short_retry_not_before.is_empty());
    }

    #[test]
    fn fresh_ledger_burst_still_expires_under_the_default_grace() {
        // Control case proving the burst test above is sensitive: with the
        // 10s kernel default (all backtests), the same 20s of slow
        // submission deletes the unseen intents and parks every level
        // behind `retry_not_before`.
        let params = burst_params(DEFAULT_SNAPSHOT_GRACE_MS);
        let started = drive(
            &params,
            GridLedger::default(),
            0,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        let settled = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        assert_eq!(
            settled.ledger.retry_not_before.len(),
            8,
            "every unseen level must be parked, got intents={} retries={:?}",
            settled.ledger.intents.len(),
            settled.ledger.retry_not_before
        );
    }

    #[test]
    fn wide_grace_intents_seen_by_expiry_are_not_retried() {
        // End of the incident timeline done right: with the wide grace the
        // burst orders reach the venue inside the window and appear in the
        // snapshot by t+20s, so every intent is seen and none is retried.
        let params = burst_params(60_000);
        let started = drive(
            &params,
            GridLedger::default(),
            0,
            100.0,
            100.2,
            0.0,
            &[],
            &[],
            true,
        );
        let resting = opens_from(&started.entries);
        assert_eq!(resting.len(), 8);
        let settled = drive(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            0.0,
            &[],
            &resting,
            true,
        );
        assert!(
            settled.ledger.intents.iter().all(|intent| intent.seen),
            "all intents must be marked seen, got {:?}",
            settled.ledger.intents
        );
        assert!(settled.ledger.retry_not_before.is_empty());
    }

    #[test]
    fn tp_and_entry_intents_share_the_configured_grace() {
        // Both kinds ride the host's serialized submission pace: entry
        // bursts at first start, TP bursts after a restart that kept lots.
        // With a 60s grace both a 20s-old unseen entry and TP intent
        // survive; past the window both expire (TP strike, entry retry).
        let params = burst_params(60_000);
        let mut ledger = ledger_with_one_long_lot();
        let intent = |kind: IntentKind, level: u32, lot_id: u64, price: f64| GridIntent {
            kind,
            level,
            lot_id,
            price,
            qty: 1.0,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: 0,
            generation: 1,
            spacing: 1.0,
            cancel_requested: false,
            seen: false,
            book_side: BookSide::Long,
            carried: false,
        };
        ledger.intents = vec![
            intent(IntentKind::Entry, 2, 0, 98.0),
            intent(IntentKind::Tp, 1, 1, 100.0),
        ];
        finalize_intents(&params, &mut ledger, 20_000, exchange().price_step);
        assert_eq!(
            ledger.intents.len(),
            2,
            "both intents inside the wide grace must survive, got {:?}",
            ledger.intents
        );
        assert!(ledger.tp_reject_strikes.is_empty());
        assert!(ledger.retry_not_before.is_empty());

        finalize_intents(&params, &mut ledger, 70_000, exchange().price_step);
        assert!(
            ledger.intents.is_empty(),
            "past the window both intents expire, got {:?}",
            ledger.intents
        );
        assert_eq!(ledger.tp_reject_strikes, vec![(1, 1)]);
        assert_eq!(ledger.retry_not_before.len(), 1);
    }

    #[test]
    fn starved_tp_burst_survives_under_the_wide_grace() {
        // Regression: with TPs on the 10s default this loop accumulated 5
        // strikes on the tail lots (dead_lots on the next planning step).
        // Both kinds now share the host grace, so 20s-old unseen TP intents
        // survive and no strike is recorded.
        let params = burst_params(60_000);
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.equity_snapshot = 10_000.0;
        for id in 1..=8u64 {
            ledger.lots.push(GridLot {
                id,
                qty: 1.0,
                entry_price: 99.0,
                tp_price: 100.0,
                generation: 1,
                level: id as u32,
                book_side: BookSide::Long,
            });
        }
        for round in 0..5u32 {
            let now = (round as u64 + 1) * 20_000;
            ledger.intents.retain(|i| i.kind != IntentKind::Tp);
            for id in 1..=8u64 {
                ledger.intents.push(GridIntent {
                    kind: IntentKind::Tp,
                    level: id as u32,
                    lot_id: id,
                    price: 100.0,
                    qty: 1.0,
                    filled_qty: 0.0,
                    fill_notional: 0.0,
                    placed_ms: now - 20_000,
                    generation: 1,
                    spacing: 1.0,
                    cancel_requested: false,
                    seen: id <= 3,
                    book_side: BookSide::Long,
                    carried: false,
                });
            }
            finalize_intents(&params, &mut ledger, now, exchange().price_step);
        }
        assert!(
            ledger.tp_reject_strikes.is_empty(),
            "no TP strike may accrue inside the wide grace, got {:?}",
            ledger.tp_reject_strikes
        );
        assert!(ledger.dead_lots.is_empty());
        let settled = drive(&params, ledger, 120_000, 100.0, 100.2, 8.0, &[], &[], false);
        assert!(
            settled.ledger.dead_lots.is_empty(),
            "no lot may be given up on, got {:?}",
            settled.ledger.dead_lots
        );
    }

    #[test]
    fn snapshot_grace_defaults_and_stays_out_of_the_fingerprint() {
        // Backtest/optimizer JSON never carries the field: absence must mean
        // the 10s kernel default, preserving backtest semantics exactly.
        let mut value =
            serde_json::to_value(long_params()).expect("params serialise");
        value
            .as_object_mut()
            .expect("params object")
            .remove("snapshot_grace_ms");
        let parsed: UniversalGridParams =
            serde_json::from_value(value).expect("params without grace field parse");
        assert_eq!(parsed.snapshot_grace_ms, DEFAULT_SNAPSHOT_GRACE_MS);

        // The grace is a host pacing knob, not strategy identity: raising it
        // for live must not change the ledger fingerprint (which would halt
        // every running instance on deploy).
        let mut wide = long_params();
        wide.snapshot_grace_ms = 60_000;
        assert_eq!(
            params_fingerprint(&wide),
            params_fingerprint(&long_params())
        );
        // And zero can never shrink the window to expiring on the next cycle.
        let mut zero = long_params();
        zero.snapshot_grace_ms = 0;
        assert_eq!(snapshot_grace_ms(&zero), DEFAULT_SNAPSHOT_GRACE_MS);
    }

    #[test]
    fn equity_pct_level_below_venue_minimum_is_skipped() {
        let mut params = long_params();
        params.qty_rule = QtyRule::EquityPct;
        params.qty_value = 2e-5;
        params.max_active_entries = 1.0;
        params.cooldown_seconds = 0.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(started.ledger.intents.len(), 1);
        let resting = opens_from(&started.entries);
        // Balance collapses: the next level would round to zero quantity and
        // must be skipped instead of emitting an order the validator rejects.
        let update = drive_with_balance(
            &params,
            started.ledger,
            20_000,
            100.0,
            100.2,
            10.0,
            0.0,
            &[],
            &resting,
            true,
        );
        assert!(update
            .entries
            .iter()
            .all(|order| (order.price - 98.0).abs() > 1e-9));
        assert_eq!(update.entries.len(), 1, "only the already-resting level remains");
    }

    #[test]
    fn stopped_with_only_ignored_position_stays_stopped() {
        let mut params = long_params();
        params.carried_mode = CarriedMode::Ignore;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.equity_snapshot = 10_000.0;
        ledger.phase = GridPhase::Stopped;
        ledger.ignored_qty = 2.0;
        let update = drive(&params, ledger, 20_000, 100.0, 100.2, 2.0, &[], &[], true);
        assert_eq!(update.ledger.phase, GridPhase::Stopped);
    }

    #[test]
    fn wakeup_includes_the_short_side_gates_in_neutral_mode() {
        let mut params = long_params();
        params.direction_mode = DirectionMode::Neutral;
        params.levels_down = 1.0;
        params.levels_up = 1.0;
        params.max_active_entries = 1.0;
        params.cooldown_seconds = 300.0;
        params.tp_cooldown_seconds = 60.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.equity_snapshot = 10_000.0;
        ledger.entry_burst = false;
        ledger.short_entry_burst = false;
        ledger.last_entry_ms = 0;
        ledger.short_last_entry_ms = 100_000;
        let update = drive_side(
            &params,
            ledger,
            350_000,
            99.9,
            100.1,
            0.0,
            0.0,
            &[],
            &[],
            true,
            BookSide::Long,
        );
        // Long gate expired at 300s, the short gate opens at 400s.
        assert_eq!(update.next_wakeup_ms, Some(400_000));
    }

    #[test]
    fn wakeup_is_none_when_every_slot_is_already_placed() {
        // Nothing is waiting on a gate: entries are at their cap and there is no
        // lot to protect, so asking to be woken at the next gate opening would
        // only buy an empty cycle.
        let mut params = long_params();
        params.max_active_entries = 3.0;
        params.cooldown_seconds = 300.0;
        params.tp_cooldown_seconds = 60.0;
        let started = drive(&params, GridLedger::default(), 0, 100.0, 100.2, 0.0, &[], &[], true);
        assert_eq!(
            started
                .ledger
                .intents
                .iter()
                .filter(|intent| intent.kind == IntentKind::Entry)
                .count(),
            3
        );
        assert!(started.ledger.lots.is_empty());
        assert_eq!(started.next_wakeup_ms, None);
    }

    #[test]
    fn closing_drops_phantom_lots_when_the_venue_is_flat() {
        // A close_all flatten only ever sends the real position, so the ledger
        // can be left holding lots the account no longer has. The mismatch check
        // halts, the exit trigger (still true) puts it back into Closing, and the
        // flatten has nothing left to send. Without dropping the phantom entries
        // the side bounces Closing <-> Halted forever with a residual it can
        // never flatten, and its take-profit stays in the ideal set.
        let mut params = long_params();
        params.timeout_seconds = 1.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 1_000.0;
        ledger.phase = GridPhase::Closing;
        ledger.halt_reason = "exit".into();
        ledger.lots = vec![
            GridLot {
                id: 1,
                qty: 1.5,
                entry_price: 99.0,
                tp_price: 100.0,
                generation: 1,
                level: 1,
                book_side: BookSide::Long,
            },
            GridLot {
                id: 2,
                qty: 1.5,
                entry_price: 98.0,
                tp_price: 99.0,
                generation: 1,
                level: 2,
                book_side: BookSide::Long,
            },
        ];
        ledger.intents = vec![GridIntent {
            kind: IntentKind::Tp,
            level: 1,
            lot_id: 1,
            price: 100.0,
            qty: 1.5,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: 0,
            generation: 1,
            spacing: 1.0,
            cancel_requested: false,
            seen: true,
            book_side: BookSide::Long,
            carried: false,
        }];
        ledger.dead_lots = vec![2];
        // One zero reading is not enough: a stale snapshot at zero must not
        // wipe lots and their take-profits. The drop needs two in a row.
        let first = drive(&params, ledger, 10_000, 99.0, 99.1, 0.0, &[], &[], false);
        assert_eq!(first.ledger.lots.len(), 2, "one stale zero must not drop lots");
        assert_eq!(first.ledger.phase, GridPhase::Closing);
        let update = drive(&params, first.ledger, 20_000, 99.0, 99.1, 0.0, &[], &[], false);
        assert!(
            update.closes.is_empty(),
            "no close order for a position the venue does not hold"
        );
        assert!(update.ledger.lots.is_empty());
        assert!(update.ledger.intents.is_empty());
        assert!(
            update.ledger.dead_lots.is_empty(),
            "bookkeeping for a closed lot must not linger"
        );
        assert_eq!(update.ledger.phase, GridPhase::Stopped);
    }

    #[test]
    fn repeated_take_profit_rejections_park_the_lot_as_dead() {
        // A take-profit that never shows up in the snapshot was refused by the
        // venue. Retrying forever floods it and leaves the lot unprotected
        // either way, so the kernel gives up after TP_REJECT_LIMIT strikes and
        // reports the lot instead of silently re-arming.
        let params = long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 1_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        ledger.intents = vec![GridIntent {
            kind: IntentKind::Tp,
            level: 1,
            lot_id: 1,
            price: 100.0,
            qty: 1.0,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: 0,
            generation: 1,
            spacing: 1.0,
            cancel_requested: false,
            seen: true,
            book_side: BookSide::Long,
            carried: false,
        }];
        ledger.tp_placed_once = true;
        ledger.last_tp_ms = 0;
        let mut retried_after_first_rejection = 0;
        for tick in 1..=5u64 {
            // Each tick is past the snapshot grace (10s) and the 60s TP
            // cooldown, so the rejection is recorded and a retry may be placed.
            let update = drive(
                &params,
                ledger,
                tick * 61_000,
                99.5,
                99.6,
                1.0,
                &[],
                &[],
                false,
            );
            if tick == 1 {
                retried_after_first_rejection = update.closes.len();
            }
            ledger = update.ledger;
        }
        assert!(
            retried_after_first_rejection > 0,
            "the first rejection must be retried, not abandoned"
        );
        assert_eq!(ledger.tp_reject_strikes, vec![(1, TP_REJECT_LIMIT)]);
        assert_eq!(ledger.dead_lots, vec![1]);
        assert!(
            ledger.intents.iter().all(|intent| intent.kind != IntentKind::Tp),
            "no take-profit may be placed for a dead lot"
        );
        let quiet = drive(&params, ledger, 6 * 61_000, 99.5, 99.6, 1.0, &[], &[], false);
        assert!(
            quiet
                .closes
                .iter()
                .all(|order| order.order_type != OrderType::CloseUniversalGridLong),
            "a dead lot must not keep sending orders"
        );
        assert_eq!(quiet.ledger.dead_lots, vec![1], "the report must persist");
    }

    #[test]
    fn dead_lot_does_not_block_other_lots_take_profit() {
        // A dead lot must not consume a take-profit slot: with
        // `max_active_tp = 1` it would otherwise block every later lot's
        // take-profit for as long as it stays open.
        let mut params = long_params();
        params.tp_cooldown_seconds = 0.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 1_000.0;
        ledger.lots = vec![
            GridLot {
                id: 1,
                qty: 1.0,
                entry_price: 99.0,
                tp_price: 100.0,
                generation: 1,
                level: 1,
                book_side: BookSide::Long,
            },
            GridLot {
                id: 2,
                qty: 1.0,
                entry_price: 98.0,
                tp_price: 99.0,
                generation: 1,
                level: 2,
                book_side: BookSide::Long,
            },
        ];
        ledger.dead_lots = vec![1];
        let update = drive(&params, ledger, 20_000, 99.5, 99.6, 2.0, &[], &[], false);
        assert!(
            update
                .closes
                .iter()
                .any(|order| (order.price - 99.0).abs() < 1e-9 && (order.qty + 1.0).abs() < 1e-9),
            "the live lot behind the dead one must still get its take-profit, got {:?}",
            update.closes
        );
        assert!(
            update
                .closes
                .iter()
                .all(|order| (order.price - 100.0).abs() > 1e-9),
            "no take-profit order may be sent for the dead lot"
        );
    }

    #[test]
    fn take_profit_rejection_strikes_accumulate_on_fast_cycles() {
        // At live cycle rates (seconds, inside the 10s snapshot grace) a
        // rejected take-profit must still accumulate strikes. Clearing the
        // streak on mere grace-window presence of the intent would reset it
        // every cycle and the lot would never be parked.
        let mut params = long_params();
        params.tp_cooldown_seconds = 0.0;
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 1_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        ledger.intents = vec![GridIntent {
            kind: IntentKind::Tp,
            level: 1,
            lot_id: 1,
            price: 100.0,
            qty: 1.0,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: 0,
            generation: 1,
            spacing: 1.0,
            cancel_requested: false,
            seen: true,
            book_side: BookSide::Long,
            carried: false,
        }];
        ledger.tp_placed_once = true;
        ledger.last_tp_ms = 0;
        for tick in 1..=60u64 {
            let update = drive(
                &params,
                ledger,
                tick * 1_000,
                99.5,
                99.6,
                1.0,
                &[],
                &[],
                false,
            );
            ledger = update.ledger;
        }
        assert_eq!(ledger.tp_reject_strikes, vec![(1, TP_REJECT_LIMIT)]);
        assert_eq!(ledger.dead_lots, vec![1]);
        assert!(ledger.intents.iter().all(|intent| intent.kind != IntentKind::Tp));
    }

    #[test]
    fn flat_position_emits_no_take_profit_orders_when_closes_not_wanted() {
        // A phantom lot with no real position must halt cleanly, not emit a
        // take-profit the venue validator rejects as closing a flat account.
        let params = long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        let update = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            20_000,
            &[],
            &[],
            ledger,
            true,
            false,
            EMABands::default(),
            BookSide::Long,
        )
        .expect("step");
        assert!(
            update.closes.is_empty(),
            "no close orders may be emitted when closes are not wanted, got {:?}",
            update.closes
        );
        assert_eq!(
            update.ledger.phase,
            GridPhase::Running,
            "the first disagreement only opens the grace window for a late fill"
        );
        let settled = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            36_000,
            &[],
            &[],
            update.ledger,
            true,
            false,
            EMABands::default(),
            BookSide::Long,
        )
        .expect("step");
        assert_eq!(settled.ledger.phase, GridPhase::Halted);
    }

    fn ema_gated_long_params() -> UniversalGridParams {
        let mut params = long_params();
        params.ema_gate_mode = EmaGateMode::Initial;
        params.ema_span_0 = 60.0;
        params.ema_span_1 = 600.0;
        params.initial_ema_dist = 0.01;
        params
    }

    #[test]
    fn ema_gate_blocks_initial_long_entries_until_price_reaches_band() {
        // Price (100.1) is far above the band edge (90 * 0.99 = 89.1): like
        // trailing_martingale's initial gate, the first entry waits for the
        // drop into the EMA band instead of deploying the grid mid-air.
        let params = ema_gated_long_params();
        let bands = EMABands { lower: 90.0, upper: 110.0 };
        let update = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            bands,
            BookSide::Long,
        )
        .expect("step");
        assert!(update.entries.is_empty(), "initial entries must wait for the band");
        assert!(update.ledger.intents.is_empty());
    }

    #[test]
    fn ema_gate_allows_initial_long_entries_inside_band() {
        let params = ema_gated_long_params();
        // Band edge 102 * 0.99 = 100.98 >= reference 100.1: inside the band.
        let bands = EMABands { lower: 102.0, upper: 110.0 };
        let update = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            bands,
            BookSide::Long,
        )
        .expect("step");
        assert!(
            update.entries.iter().any(|order| (order.price - 99.0).abs() < 1e-9),
            "inside the band the nearest level must be placed, got {:?}",
            update.entries
        );
    }

    #[test]
    fn ema_gate_lifts_once_a_lot_exists() {
        // Only the first entry is gated. Once a lot exists, add-on levels
        // deploy at grid prices regardless of where price sits vs the band.
        let params = ema_gated_long_params();
        let mut ledger = GridLedger::default();
        ledger.anchor = 100.0;
        ledger.spacing = 1.0;
        ledger.generation = 1;
        ledger.started_ms = 0;
        ledger.equity_snapshot = 10_000.0;
        ledger.lots = vec![GridLot {
            id: 1,
            qty: 1.0,
            entry_price: 99.0,
            tp_price: 100.0,
            generation: 1,
            level: 1,
            book_side: BookSide::Long,
        }];
        let bands = EMABands { lower: 90.0, upper: 110.0 };
        let update = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            1.0,
            0.0,
            20_000,
            &[],
            &[],
            ledger,
            true,
            true,
            bands,
            BookSide::Long,
        )
        .expect("step");
        assert!(
            update.entries.iter().any(|order| (order.price - 98.0).abs() < 1e-9),
            "add-on levels must deploy once a lot exists, got {:?}",
            update.entries
        );
    }

    #[test]
    fn ema_gate_short_mirror() {
        let mut params = ema_gated_long_params();
        params.direction_mode = DirectionMode::Short;
        params.levels_down = 0.0;
        params.levels_up = 10.0;
        let blocked = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            EMABands { lower: 90.0, upper: 110.0 },
            BookSide::Short,
        )
        .expect("step");
        assert!(blocked.entries.is_empty(), "short initial entries wait above the band edge");
        let allowed = step(
            &params,
            &exchange(),
            &book(100.0, 100.2),
            10_000.0,
            0.0,
            0.0,
            0,
            &[],
            &[],
            GridLedger::default(),
            true,
            true,
            EMABands { lower: 90.0, upper: 95.0 },
            BookSide::Short,
        )
        .expect("step");
        assert!(
            allowed
                .entries
                .iter()
                .any(|order| (order.price - 101.0).abs() < 1e-9),
            "inside the band the nearest short level must be placed, got {:?}",
            allowed.entries
        );
    }

    #[test]
    fn ema_gate_validation_rejects_bad_spans_modes_and_dist() {
        let mut params = ema_gated_long_params();
        assert!(validate_arithmetic(&params).is_ok());
        params.ema_span_0 = 0.0;
        assert!(validate_arithmetic(&params).is_err());
        let mut params = ema_gated_long_params();
        params.ema_gate_mode = EmaGateMode::All;
        assert!(validate_arithmetic(&params).is_err());
        let mut params = ema_gated_long_params();
        params.initial_ema_dist = 5.0;
        assert!(validate_arithmetic(&params).is_err());
    }
}
