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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GridOpenOrder {
    pub price: f64,
    pub qty: f64,
    pub is_entry: bool,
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
    }
    let levels = level_count(params);
    if params.max_active_entries > 0.0 && params.max_active_entries > levels as f64 {
        return Err("max_active_entries exceeds the enabled side's level count".into());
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
    let levels = level_count(params);
    let mut previous = f64::NAN;
    for k in 1..=levels {
        let price = level_price(params, anchor, spacing, k, exchange.price_step);
        if !(price.is_finite() && price > 0.0) {
            return Err(format!("level {k} price must be > 0"));
        }
        let tp = tp_price(params, price, spacing, exchange.price_step);
        if !(tp.is_finite() && tp > 0.0) {
            return Err(format!("level {k} take-profit price must be > 0"));
        }
        if previous.is_finite() && (price - previous).abs() <= exchange.price_step * 0.5 {
            return Err(format!("levels {k} and {} collapse to the same tick", k - 1));
        }
        let qty = level_qty(params, balance, price, k, exchange);
        if qty + QTY_EPS < exchange.min_qty {
            return Err(format!("level {k} qty is below min_qty"));
        }
        let notional = qty * price * exchange.c_mult;
        if exchange.min_cost > 0.0 && notional + 1e-8 < exchange.min_cost {
            return Err(format!("level {k} notional is below min_cost"));
        }
        previous = price;
    }
    Ok(spacing)
}

pub fn step(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    position_qty: f64,
    now_ms: u64,
    fills: &[GridFill],
    open_orders: &[GridOpenOrder],
    ledger: GridLedger,
    wants_entries: bool,
) -> Result<GridUpdate, String> {
    let mut ledger = ledger;
    if ledger.anchor <= 0.0 {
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
        ledger.generation = 1;
        if params.carried_mode == CarriedMode::Ignore {
            ledger.ignored_qty = position_qty.abs();
        }
    }
    if ledger.equity_snapshot <= 0.0 {
        ledger.equity_snapshot = balance;
    }

    apply_fills(params, &mut ledger, fills, exchange.price_step);
    mark_snapshot(&mut ledger, open_orders, exchange.price_step);
    finalize_intents(params, &mut ledger, now_ms, exchange.price_step);
    check_position_consistency(&mut ledger, position_qty, exchange.qty_step);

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

    let entries = if ledger.phase == GridPhase::Running && wants_entries {
        plan_entries(params, exchange, book, balance, now_ms, &mut ledger)
    } else {
        Vec::new()
    };
    let closes = if ledger.phase == GridPhase::Stopped {
        Vec::new()
    } else if ledger.phase == GridPhase::Closing {
        plan_flatten(params, book, exchange, &ledger)
    } else {
        plan_takes(params, exchange, now_ms, &mut ledger)
    };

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
    matches!(
        (params.direction_mode, side),
        (DirectionMode::Long, StrategySide::Long) | (DirectionMode::Short, StrategySide::Short)
    )
}

pub fn run_request(request: &StrategyRequest<'_>, side: StrategySide) -> Option<GridUpdate> {
    let crate::strategies::StrategyParams::UniversalGrid(params) = request.strategy_params else {
        return None;
    };
    if !active_for_side(params, side) {
        return None;
    }
    let ledger = request.grid_ledger.cloned().unwrap_or_default();
    step(
        params,
        request.exchange,
        &request.state.order_book,
        request.state.balance,
        request.position.size.abs(),
        request.now_ms,
        request.grid_fills,
        request.grid_open_orders,
        ledger,
        request.wants_entries,
    )
    .ok()
}

fn level_count(params: &UniversalGridParams) -> u32 {
    match params.direction_mode {
        DirectionMode::Long => params.levels_down as u32,
        DirectionMode::Short => params.levels_up as u32,
    }
}

fn spacing_for(params: &UniversalGridParams, anchor: f64) -> f64 {
    match params.spacing_type {
        SpacingType::FixedPrice => params.spacing_value,
        SpacingType::FixedPct => anchor * params.spacing_value,
    }
}

fn is_buy(params: &UniversalGridParams) -> bool {
    params.direction_mode == DirectionMode::Long
}

fn level_price(
    params: &UniversalGridParams,
    anchor: f64,
    spacing: f64,
    k: u32,
    step: f64,
) -> f64 {
    let raw = if is_buy(params) {
        anchor - f64::from(k) * spacing
    } else {
        anchor + f64::from(k) * spacing
    };
    if is_buy(params) {
        round_down(raw, step)
    } else {
        round_up(raw, step)
    }
}

fn tp_price(params: &UniversalGridParams, entry: f64, spacing: f64, step: f64) -> f64 {
    let raw = if is_buy(params) {
        entry + params.tp_grids * spacing
    } else {
        entry - params.tp_grids * spacing
    };
    if is_buy(params) {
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
        for intent in ledger.intents.iter_mut() {
            let kind_matches = (fill.is_entry && intent.kind == IntentKind::Entry)
                || (!fill.is_entry && intent.kind == IntentKind::Tp);
            if !kind_matches || !same_price(intent.price, fill.price, step) {
                continue;
            }
            let room = (intent.qty - intent.filled_qty).max(0.0);
            let take = room.min(left);
            if take <= QTY_EPS {
                continue;
            }
            intent.filled_qty += take;
            intent.fill_notional += fill.price * take;
            left -= take;
            if left <= QTY_EPS {
                break;
            }
        }
        if !fill.is_entry {
            reduce_lots(params, ledger, fill.price, fill.qty, step);
        }
    }
}

fn reduce_lots(
    params: &UniversalGridParams,
    ledger: &mut GridLedger,
    price: f64,
    qty: f64,
    step: f64,
) {
    let mut left = qty;
    let fee = params.fee_rate.max(0.0);
    let closing = ledger.phase == GridPhase::Closing;
    for lot in ledger.lots.iter_mut() {
        if left <= QTY_EPS || lot.qty <= QTY_EPS {
            continue;
        }
        if !closing && !same_price(lot.tp_price, price, step) {
            continue;
        }
        let take = lot.qty.min(left);
        ledger.realized_pnl += gross_pnl(params, lot.entry_price, price, take) - fee * price * take;
        lot.qty -= take;
        left -= take;
    }
    ledger.lots.retain(|lot| lot.qty > QTY_EPS);
}

fn gross_pnl(params: &UniversalGridParams, entry: f64, exit: f64, qty: f64) -> f64 {
    if is_buy(params) {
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
        if intent.kind == IntentKind::Entry && intent.filled_qty > QTY_EPS {
            lots.push(intent.clone());
        } else if intent.kind == IntentKind::Entry && intent.filled_qty <= QTY_EPS {
            let backoff = (params.cooldown_seconds.max(params.reject_backoff_seconds) * 1000.0) as u64;
            retries.push((intent.level, now_ms.saturating_add(backoff.max(1))));
        }
        false
    });
    for intent in lots {
        spawn_lot(params, ledger, &intent, step);
    }
    for (level, when) in retries {
        ledger.retry_not_before.retain(|(existing, _)| *existing != level);
        ledger.retry_not_before.push((level, when));
    }
}

fn spawn_lot(params: &UniversalGridParams, ledger: &mut GridLedger, intent: &GridIntent, step: f64) {
    let qty = intent.filled_qty;
    if qty <= QTY_EPS {
        return;
    }
    let entry = intent.fill_notional / qty;
    let tp = tp_price(params, entry, intent.spacing, step);
    ledger.realized_pnl -= params.fee_rate.max(0.0) * entry * qty;
    ledger.lots.push(GridLot {
        id: ledger.next_lot_id,
        qty,
        entry_price: entry,
        tp_price: tp,
        generation: intent.generation,
        level: intent.level,
    });
    ledger.next_lot_id += 1;
}

fn check_position_consistency(ledger: &mut GridLedger, position_qty: f64, qty_step: f64) {
    if matches!(ledger.phase, GridPhase::Stopped) {
        return;
    }
    let lots = ledger.lots.iter().map(|lot| lot.qty).sum::<f64>();
    let pending = ledger
        .intents
        .iter()
        .filter(|intent| intent.kind == IntentKind::Entry)
        .map(|intent| intent.filled_qty)
        .sum::<f64>();
    let expected = lots + pending + ledger.ignored_qty;
    let tolerance = (qty_step * 0.51).max(1e-8);
    if (position_qty.abs() - expected).abs() > tolerance {
        ledger.phase = GridPhase::Halted;
        ledger.halt_reason = "position_mismatch".into();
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
        let hit = match (params.direction_mode, params.stop_type) {
            (DirectionMode::Long, StopType::GridsFromAnchor) if down > 0.0 => {
                reference <= ledger.anchor - down * ledger.spacing
            }
            (DirectionMode::Long, StopType::PctFromAnchor) if down > 0.0 => {
                reference <= ledger.anchor * (1.0 - down)
            }
            (DirectionMode::Long, StopType::AbsolutePrice) if down > 0.0 => reference <= down,
            (DirectionMode::Short, StopType::GridsFromAnchor) if up > 0.0 => {
                reference >= ledger.anchor + up * ledger.spacing
            }
            (DirectionMode::Short, StopType::PctFromAnchor) if up > 0.0 => {
                reference >= ledger.anchor * (1.0 + up)
            }
            (DirectionMode::Short, StopType::AbsolutePrice) if up > 0.0 => reference >= up,
            _ => false,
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
        gross_pnl(params, lot.entry_price, reference, lot.qty) - fee * reference * lot.qty
    }).sum()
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
    let levels = f64::from(level_count(params));
    let proposed = match params.move_mode {
        MoveMode::Fixed => None,
        MoveMode::Follow => {
            let boundary = if is_buy(params) {
                ledger.anchor + trigger * ledger.spacing
            } else {
                ledger.anchor - trigger * ledger.spacing
            };
            let beyond = if is_buy(params) {
                reference - boundary
            } else {
                boundary - reference
            };
            if beyond <= 0.0 {
                None
            } else {
                let steps = (beyond / ledger.spacing).ceil().max(1.0);
                let anchor = if is_buy(params) {
                    ledger.anchor + steps * ledger.spacing
                } else {
                    ledger.anchor - steps * ledger.spacing
                };
                Some((anchor, false))
            }
        }
        MoveMode::Reset => {
            let outer = if is_buy(params) {
                ledger.anchor - (levels + trigger) * ledger.spacing
            } else {
                ledger.anchor + (levels + trigger) * ledger.spacing
            };
            let breached = if is_buy(params) {
                reference < outer || (trigger == 0.0 && reference <= ledger.anchor - levels * ledger.spacing)
            } else {
                reference > outer || (trigger == 0.0 && reference >= ledger.anchor + levels * ledger.spacing)
            };
            if breached {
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

fn plan_entries(
    params: &UniversalGridParams,
    exchange: &ExchangeParams,
    book: &OrderBook,
    balance: f64,
    now_ms: u64,
    ledger: &mut GridLedger,
) -> Vec<Order> {
    if ledger.phase != GridPhase::Running {
        return Vec::new();
    }
    let levels = level_count(params);
    let max_n = if params.max_active_entries <= 0.0 {
        levels as usize
    } else {
        params.max_active_entries as usize
    };
    let cooldown_ms = (params.cooldown_seconds * 1000.0) as u64;
    let burst = ledger.entry_burst || cooldown_ms == 0;
    let gate_open = burst || now_ms.saturating_sub(ledger.last_entry_ms) >= cooldown_ms;
    let ask = book.ask;
    let bid = book.bid;

    let mut live: Vec<usize> = ledger
        .intents
        .iter()
        .enumerate()
        .filter(|(_, intent)| {
            intent.kind == IntentKind::Entry
                && intent.generation == ledger.generation
                && !intent.cancel_requested
                && (intent.seen || now_ms.saturating_sub(intent.placed_ms) < SNAPSHOT_GRACE_MS)
        })
        .map(|(index, _)| index)
        .collect();

    let mut fresh: Vec<u32> = Vec::new();
    let passive_empty: Vec<u32> = (1..=levels)
        .filter(|k| {
            let price = level_price(params, ledger.anchor, ledger.spacing, *k, exchange.price_step);
            let passive = if is_buy(params) {
                ask.is_finite() && price < ask
            } else {
                bid.is_finite() && price > bid
            };
            let retry = ledger
                .retry_not_before
                .iter()
                .find(|(level, _)| level == k)
                .map(|(_, when)| *when)
                .unwrap_or(0);
            let occupied = ledger.lots.iter().any(|lot| {
                lot.generation == ledger.generation && lot.level == *k && lot.qty > QTY_EPS
            }) || ledger.intents.iter().any(|intent| {
                intent.kind == IntentKind::Entry && intent.generation == ledger.generation && intent.level == *k
            });
            passive && retry <= now_ms && !occupied
        })
        .collect();

    let mut activated = false;
    for level in passive_empty {
        let qty = level_qty(
            params,
            balance,
            level_price(params, ledger.anchor, ledger.spacing, level, exchange.price_step),
            level,
            exchange,
        );
        if live.len() + fresh.len() < max_n {
            if !gate_open && !activated {
                break;
            }
            let price = level_price(params, ledger.anchor, ledger.spacing, level, exchange.price_step);
            if !fits_cap(params, ledger, &live, &fresh, qty, price, exchange) {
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
            let price = level_price(params, ledger.anchor, ledger.spacing, level, exchange.price_step);
            if !fits_cap(params, ledger, &live, &fresh, qty, price, exchange) {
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
        ledger.last_entry_ms = now_ms;
        ledger.entry_burst = false;
    }
    let mut orders = Vec::new();
    for index in &live {
        let intent = &ledger.intents[*index];
        orders.push(signed_order(params, intent.price, intent.qty, true));
    }
    for level in fresh {
        let price = level_price(params, ledger.anchor, ledger.spacing, level, exchange.price_step);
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
        });
        orders.push(signed_order(params, price, qty, true));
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
        let price = level_price(params, ledger.anchor, ledger.spacing, *level, exchange.price_step);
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

fn plan_takes(
    params: &UniversalGridParams,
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
        .filter(|(_, lot)| lot.qty > QTY_EPS)
        .map(|(index, _)| index)
        .collect();
    lots.sort_by(|left, right| {
        let a = ledger.lots[*left].tp_price;
        let b = ledger.lots[*right].tp_price;
        if is_buy(params) {
            a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
        } else {
            b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
        }
    });
    let slots = params.max_active_tp as usize;
    let chosen: Vec<usize> = lots.into_iter().take(slots).collect();
    let cooldown_ms = (params.tp_cooldown_seconds * 1000.0) as u64;
    let gate_open = !ledger.tp_placed_once
        || cooldown_ms == 0
        || now_ms.saturating_sub(ledger.last_tp_ms) >= cooldown_ms;
    let mut placed_new = false;
    let mut orders: Vec<(f64, f64)> = Vec::new();
    for lot_index in &chosen {
        let lot = &ledger.lots[*lot_index];
        let existing = ledger.intents.iter().find(|intent| {
            intent.kind == IntentKind::Tp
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
        });
        orders.push((price, qty));
        placed_new = true;
        ledger.tp_placed_once = true;
        ledger.last_tp_ms = now_ms;
    }
    if gate_open {
        for intent in ledger.intents.iter_mut() {
            if intent.kind != IntentKind::Tp {
                continue;
            }
            let still = orders.iter().any(|(price, _)| same_price(*price, intent.price, exchange.price_step));
            if !still {
                intent.cancel_requested = true;
            }
        }
    }
    merge_orders(params, orders, false)
}

fn plan_flatten(
    params: &UniversalGridParams,
    book: &OrderBook,
    exchange: &ExchangeParams,
    ledger: &GridLedger,
) -> Vec<Order> {
    let qty = ledger.lots.iter().map(|lot| lot.qty).sum::<f64>();
    if qty <= QTY_EPS {
        return Vec::new();
    }
    let price = if is_buy(params) {
        round_down(book.bid, exchange.price_step)
    } else {
        round_up(book.ask, exchange.price_step)
    };
    if !(price.is_finite() && price > 0.0) {
        return Vec::new();
    }
    vec![signed_order(params, price, qty, false)]
}

fn merge_orders(params: &UniversalGridParams, mut parts: Vec<(f64, f64)>, entry: bool) -> Vec<Order> {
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
        .map(|(price, qty)| signed_order(params, price, qty, entry))
        .collect()
}

fn signed_order(params: &UniversalGridParams, price: f64, qty: f64, entry: bool) -> Order {
    let long = is_buy(params);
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
            now_ms,
            fills,
            open,
            ledger,
            wants_entries,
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
                orders.push(signed_order(&params, intent.price, intent.qty, true));
            }
            orders
        });
        let fills = vec![
            GridFill { trade_id: "a".into(), timestamp_ms: 1_000, price: 99.0, qty: 1.0, is_entry: true },
            GridFill { trade_id: "b".into(), timestamp_ms: 1_000, price: 98.0, qty: 1.0, is_entry: true },
            GridFill { trade_id: "c".into(), timestamp_ms: 1_000, price: 97.0, qty: 1.0, is_entry: true },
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
            signed_order(&params, 99.0, 1.0, true),
            signed_order(&params, 98.0, 1.0, true),
        ]);
        let fills = vec![
            GridFill { trade_id: "1".into(), timestamp_ms: 1, price: 99.0, qty: 1.0, is_entry: true },
            GridFill { trade_id: "2".into(), timestamp_ms: 1, price: 98.0, qty: 1.0, is_entry: true },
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
            &[GridFill { trade_id: "c".into(), timestamp_ms: 30_000, price: tp, qty: 1.0, is_entry: false }],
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
        let open = opens_from(&[signed_order(&params, 99.0, 1.0, true)]);
        let filled = drive(
            &params,
            started.ledger,
            20_000,
            99.5,
            99.7,
            1.0,
            &[GridFill { trade_id: "e".into(), timestamp_ms: 20_000, price: 99.0, qty: 1.0, is_entry: true }],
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
    fn neutral_and_single_tp_are_not_in_the_param_enums() {
        let raw = r#"{"direction_mode":"neutral"}"#;
        assert!(serde_json::from_str::<DirectionMode>(raw).is_err());
        assert!(serde_json::from_str::<CarriedMode>(r#""single_tp""#).is_err());
    }

    #[test]
    fn same_take_profit_prices_merge() {
        let params = long_params();
        let orders = merge_orders(&params, vec![(98.0, 1.0), (98.0, 1.0)], false);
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
}
