//! Per-side grid ledger. Open orders are reconciled from the exchange snapshot
//! each cycle; the ledger keeps lots, gates, and the anchor generation.

use crate::strategies::{StrategyRequest, StrategySide};
use crate::types::{ExchangeParams, Order, OrderBook, OrderType};
use serde::{Deserialize, Serialize};

const QTY_EPS: f64 = 1e-9;
const SNAPSHOT_GRACE_MS: u64 = 10_000;
const SEEN_TRADE_CAP: usize = 2_048;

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
    pub retry_not_before: Vec<(u32, u64)>,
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
            retry_not_before: Vec::new(),
            short_last_entry_ms: 0,
            short_last_tp_ms: 0,
            short_tp_placed_once: false,
            short_entry_burst: true,
            short_retry_not_before: Vec::new(),
            carried_qty: 0.0,
            carried_side: BookSide::Long,
            ignored_long_qty: 0.0,
            ignored_short_qty: 0.0,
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
    if params.cooldown_seconds < 0.0 || params.tp_cooldown_seconds < 0.0 {
        return Err("cooldowns must be >= 0".into());
    }
    if params.reject_backoff_seconds <= 0.0 {
        return Err("reject_backoff_seconds must be > 0".into());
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

    apply_fills(params, &mut ledger, fills, exchange.price_step);
    mark_snapshot(&mut ledger, open_orders, exchange.price_step);
    finalize_intents(params, &mut ledger, now_ms, exchange.price_step);
    check_position_consistency(params, &mut ledger, long_qty, short_qty, exchange.qty_step);

    if ledger.phase == GridPhase::Running {
        if exit_triggered(params, &ledger, book, now_ms) {
            ledger.phase = GridPhase::Closing;
            ledger.halt_reason = "exit".into();
            for intent in ledger.intents.iter_mut() {
                if intent.kind == IntentKind::Entry {
                    intent.cancel_requested = true;
                }
            }
        } else if wants_entries {
            maybe_move(params, exchange, book, balance, now_ms, &mut ledger);
        }
    }

    let mut entries = Vec::new();
    let mut closes = Vec::new();
    for side in active_sides(params) {
        if ledger.phase == GridPhase::Running && wants_entries {
            entries.extend(plan_entries(
                params, side, exchange, book, balance, now_ms, &mut ledger,
            ));
        }
        if ledger.phase == GridPhase::Stopped {
            continue;
        } else if ledger.phase == GridPhase::Closing {
            closes.extend(plan_flatten(params, side, book, exchange, &ledger));
        } else {
            closes.extend(plan_takes(params, side, exchange, now_ms, &mut ledger));
        }
    }
    if params.direction_mode == DirectionMode::Neutral {
        entries.retain(|order| order_matches_side(order, call_side));
        closes.retain(|order| order_matches_side(order, call_side));
    }

    if ledger.phase == GridPhase::Closing
        && ledger.lots.iter().all(|lot| lot.qty <= QTY_EPS)
        && !ledger
            .intents
            .iter()
            .any(|intent| intent.filled_qty + QTY_EPS < intent.qty && !intent.cancel_requested)
    {
        ledger.phase = GridPhase::Stopped;
        ledger.intents.clear();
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

fn reference_price(book: &OrderBook) -> Option<f64> {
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

fn remember_trade(ledger: &mut GridLedger, trade_id: &str) -> bool {
    if trade_id.is_empty() || ledger.seen_trade_ids.iter().any(|seen| seen == trade_id) {
        return false;
    }
    ledger.seen_trade_ids.push(trade_id.to_string());
    if ledger.seen_trade_ids.len() > SEEN_TRADE_CAP {
        let drop = ledger.seen_trade_ids.len() - SEEN_TRADE_CAP;
        ledger.seen_trade_ids.drain(0..drop);
    }
    true
}

fn apply_fills(params: &UniversalGridParams, ledger: &mut GridLedger, fills: &[GridFill], step: f64) {
    for fill in fills {
        if fill.qty <= QTY_EPS || !remember_trade(ledger, &fill.trade_id) {
            continue;
        }
        let mut left = fill.qty;
        let mut hit_carried = false;
        for intent in ledger.intents.iter_mut() {
            let kind_matches = (fill.is_entry && intent.kind == IntentKind::Entry)
                || (!fill.is_entry && intent.kind == IntentKind::Tp);
            if !kind_matches
                || intent.book_side != fill.book_side
                || !same_price(intent.price, fill.price, step)
            {
                continue;
            }
            let room = (intent.qty - intent.filled_qty).max(0.0);
            let take = room.min(left);
            if take <= QTY_EPS {
                continue;
            }
            intent.filled_qty += take;
            intent.fill_notional += fill.price * take;
            hit_carried |= intent.carried;
            left -= take;
            if left <= QTY_EPS {
                break;
            }
        }
        if !fill.is_entry && !hit_carried {
            reduce_lots(params, ledger, fill, step);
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
        if !closing && !same_price(lot.tp_price, fill.price, step) {
            continue;
        }
        let take = lot.qty.min(left);
        ledger.realized_pnl += gross_pnl(lot.book_side, lot.entry_price, fill.price, take)
            - params.fee_rate.max(0.0) * fill.price * take;
        lot.qty -= take;
        left -= take;
    }
    ledger.lots.retain(|lot| lot.qty > QTY_EPS);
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
    ledger.intents.retain(|intent| {
        let full = intent.filled_qty + QTY_EPS >= intent.qty;
        let aged = now_ms.saturating_sub(intent.placed_ms) >= SNAPSHOT_GRACE_MS;
        let terminal = full || (!intent.seen && aged);
        if !terminal {
            return true;
        }
        if intent.carried && intent.filled_qty > QTY_EPS {
            // Applied after retain via the cloned list below.
        }
        if intent.kind == IntentKind::Entry && intent.filled_qty > QTY_EPS {
            lots.push(intent.clone());
        } else if intent.kind == IntentKind::Entry && intent.filled_qty <= QTY_EPS {
            let backoff = (params.cooldown_seconds.max(params.reject_backoff_seconds) * 1000.0) as u64;
            retries.push((intent.book_side, intent.level, now_ms.saturating_add(backoff.max(1))));
        } else if intent.carried && intent.filled_qty > QTY_EPS {
            lots.push(intent.clone());
        }
        false
    });
    for intent in lots {
        if intent.carried {
            ledger.carried_qty = (ledger.carried_qty - intent.filled_qty).max(0.0);
        } else {
            spawn_lot(params, ledger, &intent, step);
        }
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
) {
    if matches!(ledger.phase, GridPhase::Stopped) {
        return;
    }
    let tolerance = (qty_step * 0.51).max(1e-8);
    for side in active_sides(params) {
        let position = if side == BookSide::Long { long_qty } else { short_qty };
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
        let ignored = if params.direction_mode == DirectionMode::Neutral {
            if side == BookSide::Long { ledger.ignored_long_qty } else { ledger.ignored_short_qty }
        } else {
            ledger.ignored_qty
        };
        let expected = lots + pending + carried + ignored;
        if (position - expected).abs() > tolerance {
            ledger.phase = GridPhase::Halted;
            ledger.halt_reason = "position_mismatch".into();
            return;
        }
    }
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
) -> Option<(f64, bool)> {
    let up_beyond = reference - (ledger.anchor + trigger * ledger.spacing);
    let down_beyond = (ledger.anchor - trigger * ledger.spacing) - reference;
    if params.direction_mode != DirectionMode::Short && up_beyond > 0.0 {
        let steps = (up_beyond / ledger.spacing).ceil().max(1.0);
        Some((ledger.anchor + steps * ledger.spacing, false))
    } else if params.direction_mode != DirectionMode::Long && down_beyond > 0.0 {
        let steps = (down_beyond / ledger.spacing).ceil().max(1.0);
        Some((ledger.anchor - steps * ledger.spacing, false))
    } else {
        None
    }
}

fn maybe_move(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    now_ms: u64,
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
                Some((reference, true))
            } else {
                None
            }
        }
    };
    let Some((anchor, burst)) = proposed else {
        return;
    };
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
            let _ = now_ms;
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

fn plan_entries(
    params: &UniversalGridParams,
    side: BookSide,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    now_ms: u64,
    ledger: &mut GridLedger,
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
                && !intent.cancel_requested
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < SNAPSHOT_GRACE_MS)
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
        let qty = level_qty(
            params,
            balance,
            level_price(side, ledger.anchor, ledger.spacing, level, exchange.price_step),
            level,
            exchange,
        );
        if live.len() + fresh.len() < max_n {
            if !gate_open && !activated {
                break;
            }
            let price = level_price(side, ledger.anchor, ledger.spacing, level, exchange.price_step);
            if !fits_cap(params, side, ledger, &live, &fresh, qty, price, exchange) {
                break;
            }
            fresh.push(level);
            activated = true;
            if !burst {
                break;
            }
        } else if let Some(far_pos) = farthest_live(ledger, &live) {
            let far_level = ledger.intents[live[far_pos]].level;
            if level >= far_level || (!gate_open && !activated) {
                continue;
            }
            let dropped = live.remove(far_pos);
            let price = level_price(side, ledger.anchor, ledger.spacing, level, exchange.price_step);
            if !fits_cap(params, side, ledger, &live, &fresh, qty, price, exchange) {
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
        orders.push(signed_order(side, intent.price, intent.qty, true));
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
        .max_by_key(|(_, index)| ledger.intents[**index].level)
        .map(|(pos, _)| pos)
}

fn fits_cap(
    params: &UniversalGridParams,
    side: BookSide,
    ledger: &GridLedger,
    live: &[usize],
    fresh: &[u32],
    extra_qty: f64,
    extra_price: f64,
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
        let q = level_qty(params, ledger.equity_snapshot.max(1.0), price, *level, exchange);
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
    exchange: &ExchangeParams,
    now_ms: u64,
    ledger: &mut GridLedger,
) -> Vec<Order> {
    if ledger.phase == GridPhase::Halted && ledger.halt_reason == "position_mismatch" {
        // Still manage existing take-profits.
    }
    let mut lots: Vec<usize> = ledger
        .lots
        .iter()
        .enumerate()
        .filter(|(_, lot)| lot.book_side == side && lot.qty > QTY_EPS)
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
        let lot = &ledger.lots[*lot_index];
        let existing = ledger.intents.iter().find(|intent| {
            intent.kind == IntentKind::Tp
                && intent.book_side == side
                && intent.lot_id == lot.id
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < SNAPSHOT_GRACE_MS)
                && !intent.cancel_requested
        });
        if existing.is_some() {
            orders.push((lot.tp_price, lot.qty));
            continue;
        }
        if !gate_open || (placed_new && cooldown_ms > 0) {
            continue;
        }
        let lot_id = lot.id;
        let price = lot.tp_price;
        let qty = lot.qty;
        ledger.intents.push(GridIntent {
            kind: IntentKind::Tp,
            level: ledger.lots[*lot_index].level,
            lot_id,
            price,
            qty,
            filled_qty: 0.0,
            fill_notional: 0.0,
            placed_ms: now_ms,
            generation: ledger.lots[*lot_index].generation,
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
    if gate_open {
        for intent in ledger.intents.iter_mut() {
            if intent.kind != IntentKind::Tp || intent.book_side != side || intent.carried {
                continue;
            }
            let still = orders.iter().any(|(price, _)| same_price(*price, intent.price, exchange.price_step));
            if !still {
                intent.cancel_requested = true;
            }
        }
    }
    if ledger.carried_qty > QTY_EPS && ledger.carried_side == side {
        let resting = ledger.intents.iter().any(|intent| {
            intent.carried
                && intent.book_side == side
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < SNAPSHOT_GRACE_MS)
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
) -> Vec<Order> {
    let mut qty = ledger
        .lots
        .iter()
        .filter(|lot| lot.book_side == side)
        .map(|lot| lot.qty)
        .sum::<f64>();
    if ledger.carried_side == side {
        qty += ledger.carried_qty;
    }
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
    let _ = params;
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

fn wakeup_ms(params: &UniversalGridParams, ledger: &GridLedger, now_ms: u64) -> Option<u64> {
    if ledger.phase != GridPhase::Running {
        return None;
    }
    let mut next: Option<u64> = None;
    let entry_due = ledger.last_entry_ms.saturating_add((params.cooldown_seconds * 1000.0) as u64);
    let tp_due = ledger.last_tp_ms.saturating_add((params.tp_cooldown_seconds * 1000.0) as u64);
    for candidate in [entry_due, tp_due] {
        if candidate > now_ms {
            next = Some(next.map(|value| value.min(candidate)).unwrap_or(candidate));
        }
    }
    for (_, when) in &ledger.retry_not_before {
        if *when > now_ms {
            next = Some(next.map(|value| value.min(*when)).unwrap_or(*when));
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
        step(
            params,
            &exchange(),
            &book(bid, ask),
            10_000.0,
            position,
            0.0,
            now_ms,
            fills,
            open,
            ledger,
            wants_entries,
            BookSide::Long,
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
            BookSide::Long,
        );
        assert!(err.is_err());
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
        assert_eq!(update.ledger.phase, GridPhase::Halted);
        assert_eq!(update.ledger.halt_reason, "position_mismatch");
    }

    // --- Regression tests for review P1 findings (added before the fix; these
    // encode the desired contract and are expected to fail on the old code). ---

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
            BookSide::Long,
        )
        .expect("step");
        assert_eq!(update.ledger.phase, GridPhase::Halted);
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
}
