#include <metal_stdlib>
using namespace metal;

// Single-coin universal_grid screening kernel.
//
// One thread simulates one candidate's active book (the side selected by
// direction_mode; neutral and multi-coin runs are rejected before dispatch).
// The candle loop mirrors the exact Rust backtest cadence: resting orders
// fill first (closes before entries), then one grid step runs against the
// candle close as the reference book (bid == ask == close in the exact
// simulator), applying fills to per-lot ledger state, expiring intents,
// checking exits and anchor moves, and planning the next resting set.
// Balance accounting follows the simulator (average entry price), while
// the ledger realized accumulator follows per-lot fills, exactly as the
// Rust kernel keeps both. Fill predicates use the precomputed strict tick
// boundaries from the packed flags, so the configured limit-order fill
// buffer is honored without re-deriving it from raw prices.
//
// Lots and intents live in caller-owned scratch buffers (batch-major) so
// thread-private memory stays flat regardless of the level cap:
//   lot stride 8:    qty, entry_ticks, tp_ticks, level, generation,
//                    lot_id, strikes, dead
//   intent stride 12: kind (0 entry, 1 tp), level, lot_id, price_ticks,
//                    qty, filled_qty, placed_k, generation, spacing,
//                    cancel_requested, seen, emitted
//   retry stride 1:  retry_not_before in candle steps, indexed by level-1
// Quantities and strikes are stored as floats; every value involved is an
// exact integer far below 2^24 at the supported capacities.

constant int UG_DAILY_COLS = 8;
constant int UG_SCALAR_COLS = 66;
constant int UG_GAP_BINS = 128;
constant int UG_LOT_STRIDE = 8;
constant int UG_INTENT_STRIDE = 12;
constant float UG_QTY_EPS = 1.0e-9f;
constant float UG_INTENT_GRACE_MS = 10000.0f;

inline float ug_round_down_step(float value, float step) {
    return floor(value / step + 1.0e-9f) * step;
}

inline int ug_level_ticks(float anchor, float spacing, int level, float sgn, float step) {
    float raw = anchor - sgn * float(level) * spacing;
    return sgn > 0.0f ? int(floor(raw / step + 1.0e-9f))
                      : int(ceil(raw / step - 1.0e-9f));
}

inline int ug_tp_ticks(int entry_ticks, float price_step, float tp_grids,
                       float spacing, float sgn) {
    float raw = float(entry_ticks) * price_step + sgn * tp_grids * spacing;
    return sgn > 0.0f ? int(ceil(raw / price_step - 1.0e-9f))
                      : int(floor(raw / price_step + 1.0e-9f));
}

inline float ug_level_qty(float qty_value, int qty_rule, float qty_multiplier,
                          float balance, float price, int level, float qty_step) {
    float base = qty_value;
    if (qty_rule == 1) {
        base = qty_value / price;
    } else if (qty_rule == 2) {
        base = balance * qty_value / price;
    }
    float scaled = base;
    float mult = 1.0f;
    for (int i = 1; i < level; ++i) mult *= qty_multiplier;
    scaled *= mult;
    return ug_round_down_step(scaled, qty_step);
}

inline float ug_round_step(float value, float step) {
    return floor(value / step + 0.5f) * step;
}

inline bool ug_qty_ok(float qty, float price, float min_qty, float min_cost, float c_mult) {
    if (qty + UG_QTY_EPS < min_qty) return false;
    if (min_cost > 0.0f && qty * price * c_mult + 1.0e-8f < min_cost) return false;
    return true;
}

// Mirror of validate_lines for one book: strictly positive, strictly
// tick-separated level prices whose quantities clear the venue minimums
// at the current balance.
inline bool ug_lines_valid(float anchor, float spacing, int levels, float sgn,
                           float qty_value, int qty_rule, float qty_multiplier,
                           float tp_grids, float balance, float qty_step,
                           float price_step, float min_qty, float min_cost,
                           float c_mult) {
    int prev_ticks = 0;
    for (int lvl = 1; lvl <= levels; ++lvl) {
        int ticks = ug_level_ticks(anchor, spacing, lvl, sgn, price_step);
        float price = float(ticks) * price_step;
        if (!(price > 0.0f) || !isfinite(price)) return false;
        int tp_ticks = ug_tp_ticks(ticks, price_step, tp_grids, spacing, sgn);
        float tp = float(tp_ticks) * price_step;
        if (!(tp > 0.0f) || !isfinite(tp)) return false;
        if (lvl > 1 && abs(ticks - prev_ticks) < 1) return false;
        float qty = ug_level_qty(qty_value, qty_rule, qty_multiplier, balance,
                                 price, lvl, qty_step);
        if (!ug_qty_ok(qty, price, min_qty, min_cost, c_mult)) return false;
        prev_ticks = ticks;
    }
    return true;
}

inline void passivbot_universal_grid_impl(
    constant float* bars,
    constant int* flags,
    constant float* params,
    constant float* settings,
    constant int* sizes,
    device float* lots,
    device float* intents,
    device float* retry,
    device float* daily,
    device float* scalars,
    device int* gap_hist,
    uint b
) {
    const int B = sizes[0];
    const int T = sizes[1];
    const int D = sizes[2];
    const int P = sizes[3];
    const int first_valid = sizes[4];
    const int last_valid = sizes[6];
    const int lot_cap = sizes[7];
    const int intent_cap = sizes[8];
    const int level_cap = sizes[9];
    if (b >= uint(B)) return;

    const float qty_step = settings[0];
    const float price_step = settings[1];
    const float min_qty = settings[2];
    const float min_cost = settings[3];
    const float c_mult = settings[4];
    const float maker_fee = settings[5];
    const float starting_balance = settings[6];
    const float liq_floor = settings[7];
    const float interval_ms = settings[8];
    const bool side_long_enabled = settings[9] > 0.5f;
    const bool side_short_enabled = settings[10] > 0.5f;
    const float log_bin_scale = 127.0f / log(4000001.0f);

    const int po = int(b) * P;
    const int width = P / 2;
    // direction_mode is a fixed enum mirrored identically into both blocks.
    const int direction_code = int(params[po + 22] + 0.5f);
    const bool book_is_long = direction_code == 0;
    const int bo = book_is_long ? po : po + width;
    const float sgn = book_is_long ? 1.0f : -1.0f;
    const bool book_enabled = book_is_long ? side_long_enabled : side_short_enabled;

    const float levels_f = book_is_long ? params[bo + 0] : params[bo + 1];
    const int levels = int(levels_f + 0.5f);
    const float manual_anchor = params[bo + 2];
    const float spacing_value = params[bo + 3];
    const float qty_value = params[bo + 4];
    const float qty_multiplier = params[bo + 5];
    const float tp_grids = params[bo + 6];
    const float max_active_tp_f = params[bo + 7];
    const float tp_cooldown_seconds = params[bo + 8];
    const float max_active_entries_f = params[bo + 9];
    const float cooldown_seconds = params[bo + 10];
    const float reject_backoff_seconds = params[bo + 11];
    const float move_trigger_grids = params[bo + 12];
    const float max_position_qty = params[bo + 13];
    const float max_notional = params[bo + 14];
    const float stop_down_value = params[bo + 15];
    const float stop_up_value = params[bo + 16];
    const float take_profit_pct = params[bo + 17];
    const float stop_loss_pct = params[bo + 18];
    const float timeout_seconds = params[bo + 19];
    const float fee_rate = params[bo + 21];
    const int anchor_mode = int(params[bo + 23] + 0.5f);
    const int spacing_type = int(params[bo + 24] + 0.5f);
    const int qty_rule = int(params[bo + 25] + 0.5f);
    const int move_mode = int(params[bo + 26] + 0.5f);
    const int stop_type = int(params[bo + 27] + 0.5f);
    const float twel = params[bo + 29];
    const float twel_enforcer_threshold = params[bo + 31];
    const bool twel_gate_enabled = params[bo + 32] > 0.5f;

    const int lot_base = int(b) * lot_cap * UG_LOT_STRIDE;
    const int intent_base = int(b) * intent_cap * UG_INTENT_STRIDE;
    const int retry_base = int(b) * level_cap;

    // Ledger state.
    bool initialized = false;
    int phase = 0;  // 0 running, 1 halted, 2 closing, 3 stopped
    float anchor = 0.0f;
    float spacing = 0.0f;
    int generation = 0;
    int started_k = 0;
    float equity_snapshot = 0.0f;
    float ledger_realized = 0.0f;
    float next_lot_id = 1.0f;
    bool entry_burst = true;
    int last_entry_k = -1000000000;
    bool tp_placed_once = false;
    int last_tp_k = -1000000000;
    int n_lots = 0;
    int n_intents = 0;

    // Simulator (exchange) position and balance.
    float balance = starting_balance;
    float psize = 0.0f;
    float pprice = 0.0f;
    bool alive = book_enabled;
    int liq_day = -1;

    // Flatten order emitted by the previous generation step (Closing).
    bool flat_emitted = false;
    int flat_ticks = 0;
    float flat_qty = 0.0f;

    // Metric accumulators (directional output layout).
    float first_fill_k = -1.0f;
    float last_fill_k = -1.0f;
    float gap_max_min = 0.0f;
    float gap_sum_squared_hours = 0.0f;
    float profit_sum = 0.0f;
    float loss_sum = 0.0f;
    float fill_count = 0.0f;
    float fill_count_entry = 0.0f;
    float fill_count_long = 0.0f;
    float fills_active_days_count = 0.0f;
    int last_active_fill_day = -1;
    float realized_cumsum = 0.0f;
    float pnl_recovery_peak = -INFINITY;
    float pnl_recovery_peak_k = -1.0f;
    float pnl_recovery_max_min = 0.0f;
    float held_max_min = 0.0f;
    float held_sum_min = 0.0f;
    float held_sum_sq_min = 0.0f;
    float held_count = 0.0f;
    float pos_open_k = -1.0f;
    float position_last_fill_k = -1.0f;
    float position_unchanged_max_min = 0.0f;
    float entry_initial_pct = 0.0f;
    bool entry_initial_seen = false;
    float run_peak = -INFINITY;
    float max_dd = 0.0f;
    float last_high_k = -1.0f;
    float recovery_max_min = 0.0f;
    float account_peak = -INFINITY;
    float account_peak_k = -1.0f;
    float account_recovery_max_min = 0.0f;
    float exposure_max = 0.0f;
    float exposure_mean = 0.0f;
    float exposure_samples = 0.0f;
    float first_eq_k = -1.0f;
    float last_eq_k = -1.0f;
    bool eq_started = false;

    const int seed_k = clamp(first_valid, 0, T - 1);
    (void)seed_k;

    int cur_day = flags[2];
    bool day_touched = false;
    float day_end = 0.0f;
    float day_min = INFINITY;
    float day_dd = 0.0f;
    float day_volume = 0.0f;
    float day_has_fill = 0.0f;
    float day_start_balance = balance;
    float day_fill_count = 0.0f;

    for (int j = 0; j < UG_GAP_BINS; ++j) gap_hist[int(b) * UG_GAP_BINS + j] = 0;

    for (int k = 1; k < T - 1; ++k) {
        const int boff = k * 5;
        const int fo = k * 11;
        const float high = bars[boff + 0];
        const float low = bars[boff + 1];
        const float close = bars[boff + 2];
        const bool valid = flags[fo + 0] != 0;
        const bool can_gen = flags[fo + 1] != 0;
        const int di = flags[fo + 2];
        const int high_fill_max_tick = flags[fo + 4];
        const int low_nonfill_max_tick = flags[fo + 5];
        const float kf = float(k);
        const float now_ms = kf * interval_ms;

        if (alive && psize > 0.0f
            && !(valid && isfinite(high) && high > 0.0f
                && isfinite(low) && low > 0.0f && isfinite(close) && close > 0.0f)) {
            scalars[int(b) * UG_SCALAR_COLS + 9] = -2.0f;
            return;
        }

        if (di != cur_day) {
            if (day_touched && cur_day >= 0 && cur_day < D) {
                int o = (int(b) * D + cur_day) * UG_DAILY_COLS;
                daily[o + 0] = day_end;
                daily[o + 1] = day_min;
                daily[o + 2] = day_dd;
                daily[o + 3] = day_volume;
                daily[o + 4] = day_has_fill;
                daily[o + 5] = balance - day_start_balance;
                daily[o + 6] = balance;
                daily[o + 7] = day_fill_count;
            }
            cur_day = di;
            day_touched = false;
            day_end = 0.0f;
            day_min = INFINITY;
            day_dd = 0.0f;
            day_volume = 0.0f;
            day_has_fill = 0.0f;
            day_start_balance = balance;
            day_fill_count = 0.0f;
        }

        bool any_fill = false;
        bool book_fill = false;

        if (!valid) {
            for (int i = 0; i < n_intents; ++i) {
                intents[intent_base + i * UG_INTENT_STRIDE + 11] = 0.0f;
            }
            flat_emitted = false;
        } else if (alive) {
            // ---- Fills: closes first (take-profits, then flatten), then entries.
            for (int i = 0; i < n_intents; ++i) {
                int io = intent_base + i * UG_INTENT_STRIDE;
                if (intents[io + 0] != 1.0f) continue;  // tp intents only here
                if (intents[io + 11] <= 0.5f) continue;  // not emitted resting
                if (intents[io + 9] > 0.5f) continue;    // cancel requested
                int tt = int(intents[io + 3] + 0.5f);
                bool crossed = book_is_long ? (tt <= high_fill_max_tick)
                                            : (tt > low_nonfill_max_tick);
                if (!crossed) continue;
                float lot_id = intents[io + 2];
                int lot_idx = -1;
                for (int j = 0; j < n_lots; ++j) {
                    if (lots[lot_base + j * UG_LOT_STRIDE + 5] == lot_id
                        && lots[lot_base + j * UG_LOT_STRIDE + 0] > UG_QTY_EPS) {
                        lot_idx = j;
                        break;
                    }
                }
                if (lot_idx < 0) continue;
                int lo = lot_base + lot_idx * UG_LOT_STRIDE;
                float take = fmin(lots[lo + 0], intents[io + 4] - intents[io + 5]);
                if (take <= UG_QTY_EPS) continue;
                float fill_price = float(tt) * price_step;
                // Balance accounting uses the simulator average entry price;
                // ledger accounting uses this lot's own entry price.
                float lot_entry_price = lots[lo + 1];
                float lot_gross = sgn * (fill_price - lot_entry_price) * take * c_mult;
                float avg_gross = sgn * (fill_price - pprice) * take * c_mult;
                float fee = take * fill_price * c_mult * maker_fee;
                balance += avg_gross - fee;
                ledger_realized += lot_gross
                    - fee_rate * fill_price * take * c_mult;
                if (avg_gross > 0.0f) profit_sum += avg_gross;
                else loss_sum += fabs(avg_gross);
                realized_cumsum += avg_gross - fee;
                if (realized_cumsum > pnl_recovery_peak) {
                    if (pnl_recovery_peak_k >= 0.0f) {
                        pnl_recovery_max_min = fmax(pnl_recovery_max_min, kf - pnl_recovery_peak_k);
                    }
                    pnl_recovery_peak = realized_cumsum;
                    pnl_recovery_peak_k = kf;
                }
                fill_count += 1.0f;
                if (book_is_long) fill_count_long += 1.0f;
                day_fill_count += 1.0f;
                day_volume += take * fill_price / fmax(balance, 1.0e-12f);
                lots[lo + 0] -= take;
                intents[io + 5] += take;
                psize = fmax(ug_round_step(psize - take, qty_step), 0.0f);
                if (psize <= UG_QTY_EPS) {
                    psize = 0.0f;
                    pprice = 0.0f;
                    if (pos_open_k >= 0.0f) {
                        float held = kf - pos_open_k;
                        held_max_min = fmax(held_max_min, held);
                        held_sum_min += held;
                        held_sum_sq_min += held * held;
                        held_count += 1.0f;
                        pos_open_k = -1.0f;
                    }
                }
                any_fill = true;
                book_fill = true;
            }

            if (flat_emitted && psize > 0.0f) {
                bool crossed = book_is_long ? (flat_ticks <= high_fill_max_tick)
                                            : (flat_ticks > low_nonfill_max_tick);
                if (crossed) {
                    float fill_price = float(flat_ticks) * price_step;
                    float take = fmin(flat_qty, psize);
                    float avg_gross = sgn * (fill_price - pprice) * take * c_mult;
                    float fee = take * fill_price * c_mult * maker_fee;
                    balance += avg_gross - fee;
                    if (avg_gross > 0.0f) profit_sum += avg_gross;
                    else loss_sum += fabs(avg_gross);
                    realized_cumsum += avg_gross - fee;
                    if (realized_cumsum > pnl_recovery_peak) {
                        if (pnl_recovery_peak_k >= 0.0f) {
                            pnl_recovery_max_min = fmax(pnl_recovery_max_min, kf - pnl_recovery_peak_k);
                        }
                        pnl_recovery_peak = realized_cumsum;
                        pnl_recovery_peak_k = kf;
                    }
                    fill_count += 1.0f;
                    if (book_is_long) fill_count_long += 1.0f;
                    day_fill_count += 1.0f;
                    day_volume += take * fill_price / fmax(balance, 1.0e-12f);
                    // Reduce lots in spawn order at the flatten price.
                    float left = take;
                    for (int j = 0; j < n_lots && left > UG_QTY_EPS; ++j) {
                        int lo = lot_base + j * UG_LOT_STRIDE;
                        if (lots[lo + 0] <= UG_QTY_EPS) continue;
                        float t2 = fmin(lots[lo + 0], left);
                        float lot_gross = sgn * (fill_price - lots[lo + 1]) * t2 * c_mult;
                        ledger_realized += lot_gross - fee_rate * fill_price * t2 * c_mult;
                        lots[lo + 0] -= t2;
                        left -= t2;
                    }
                    psize = fmax(ug_round_step(psize - take, qty_step), 0.0f);
                    if (psize <= UG_QTY_EPS) {
                        psize = 0.0f;
                        pprice = 0.0f;
                        if (pos_open_k >= 0.0f) {
                            float held = kf - pos_open_k;
                            held_max_min = fmax(held_max_min, held);
                            held_sum_min += held;
                            held_sum_sq_min += held * held;
                            held_count += 1.0f;
                            pos_open_k = -1.0f;
                        }
                    }
                    any_fill = true;
                    book_fill = true;
                }
            }

            for (int i = 0; i < n_intents; ++i) {
                int io = intent_base + i * UG_INTENT_STRIDE;
                if (intents[io + 0] != 0.0f) continue;
                if (intents[io + 11] <= 0.5f) continue;
                if (intents[io + 9] > 0.5f) continue;
                int tt = int(intents[io + 3] + 0.5f);
                bool crossed = book_is_long ? (tt > low_nonfill_max_tick)
                                            : (tt <= high_fill_max_tick);
                if (!crossed) continue;
                float fill_price = float(tt) * price_step;
                float qty = intents[io + 4];
                float fee = qty * fill_price * c_mult * maker_fee;
                float bal_before = balance;
                balance -= fee;
                realized_cumsum += -fee;
                if (realized_cumsum > pnl_recovery_peak) {
                    if (pnl_recovery_peak_k >= 0.0f) {
                        pnl_recovery_max_min = fmax(pnl_recovery_max_min, kf - pnl_recovery_peak_k);
                    }
                    pnl_recovery_peak = realized_cumsum;
                    pnl_recovery_peak_k = kf;
                }
                fill_count += 1.0f;
                fill_count_entry += 1.0f;
                if (book_is_long) fill_count_long += 1.0f;
                day_fill_count += 1.0f;
                day_volume += qty * fill_price / fmax(balance, 1.0e-12f);
                bool was_flat = psize <= UG_QTY_EPS;
                float new_psize = ug_round_step(psize + qty, qty_step);
                float new_pprice = was_flat ? fill_price
                    : pprice * (psize / fmax(new_psize, 1.0e-12f))
                        + fill_price * (qty / fmax(new_psize, 1.0e-12f));
                if (was_flat) pos_open_k = kf;
                if (!entry_initial_seen) {
                    entry_initial_seen = true;
                    entry_initial_pct = bal_before > 0.0f
                        ? qty * fill_price * c_mult / bal_before : 0.0f;
                }
                psize = new_psize;
                pprice = new_pprice;
                intents[io + 5] = qty;
                any_fill = true;
                book_fill = true;
            }
        }

        if (book_fill) {
            if (position_last_fill_k >= 0.0f) {
                position_unchanged_max_min = fmax(
                    position_unchanged_max_min, kf - position_last_fill_k);
            }
            position_last_fill_k = psize > 0.0f ? kf : -1.0f;
        }
        if (any_fill) {
            day_has_fill = 1.0f;
            day_touched = true;
            if (last_fill_k >= 0.0f) {
                float gap = kf - last_fill_k;
                int bin = clamp(int(log(fmax(gap, 0.0f) + 1.0f) * log_bin_scale), 0, 127);
                gap_hist[int(b) * UG_GAP_BINS + bin] += 1;
                float gap_hours = gap * interval_ms / 3600000.0f;
                gap_sum_squared_hours += gap_hours * gap_hours;
                gap_max_min = fmax(gap_max_min, gap);
            }
            if (first_fill_k < 0.0f) first_fill_k = kf;
            last_fill_k = kf;
        }

        const bool gen = can_gen && alive;
        eq_started = eq_started || gen;

        // ---- Generation: one exact grid step against this candle's close.
        if (gen) {
            if (!initialized) {
                initialized = true;
                float ref = close;
                anchor = anchor_mode == 1 ? manual_anchor : ref;
                spacing = spacing_type == 1 ? anchor * spacing_value : spacing_value;
                started_k = k;
                equity_snapshot = balance;
                generation = 1;
                entry_burst = true;
                if (!(anchor > 0.0f) || !isfinite(anchor) || spacing <= 0.0f
                    || levels < 1 || levels > level_cap
                    || !ug_lines_valid(anchor, spacing, levels, sgn, qty_value, qty_rule,
                                       qty_multiplier, tp_grids, balance, qty_step,
                                       price_step, min_qty, min_cost, c_mult)) {
                    phase = 1;
                }
            }
            if (equity_snapshot <= 0.0f) equity_snapshot = balance;

            // Snapshot: seen == emitted last step and not fully filled.
            for (int i = 0; i < n_intents; ++i) {
                int io = intent_base + i * UG_INTENT_STRIDE;
                bool seen = intents[io + 11] > 0.5f
                    && intents[io + 5] + UG_QTY_EPS < intents[io + 4];
                intents[io + 10] = seen ? 1.0f : 0.0f;
            }
            // Finalize: spawn lots from filled entries, retire terminal
            // intents, record retries and take-profit rejection strikes.
            {
                int write = 0;
                for (int i = 0; i < n_intents; ++i) {
                    int io = intent_base + i * UG_INTENT_STRIDE;
                    bool full = intents[io + 5] + UG_QTY_EPS >= intents[io + 4];
                    float placed_ms = intents[io + 6] * interval_ms;
                    bool aged = (now_ms - placed_ms) >= UG_INTENT_GRACE_MS;
                    bool seen = intents[io + 10] > 0.5f;
                    bool terminal = full || (!seen && aged);
                    if (!terminal) {
                        if (write != i) {
                            for (int f = 0; f < UG_INTENT_STRIDE; ++f) {
                                intents[intent_base + write * UG_INTENT_STRIDE + f] = intents[io + f];
                            }
                        }
                        write += 1;
                        continue;
                    }
                    if (intents[io + 0] == 0.0f && intents[io + 5] > UG_QTY_EPS) {
                        // Spawn a lot from the filled entry intent.
                        int slot = -1;
                        for (int j = 0; j < n_lots; ++j) {
                            if (lots[lot_base + j * UG_LOT_STRIDE + 0] <= UG_QTY_EPS) { slot = j; break; }
                        }
                        if (slot < 0) {
                            if (n_lots >= lot_cap) {
                                scalars[int(b) * UG_SCALAR_COLS + 9] = -5.0f;
                                return;
                            }
                            slot = n_lots;
                            n_lots += 1;
                        }
                        int lo = lot_base + slot * UG_LOT_STRIDE;
                        float lqty = intents[io + 5];
                        int eticks = int(intents[io + 3] + 0.5f);
                        int tticks = ug_tp_ticks(eticks, price_step, tp_grids, intents[io + 8], sgn);
                        lots[lo + 0] = lqty;
                        lots[lo + 1] = float(eticks) * price_step;
                        lots[lo + 2] = float(tticks) * price_step;
                        lots[lo + 3] = intents[io + 1];
                        lots[lo + 4] = intents[io + 7];
                        lots[lo + 5] = next_lot_id;
                        lots[lo + 6] = 0.0f;
                        lots[lo + 7] = 0.0f;
                        next_lot_id += 1.0f;
                        ledger_realized -= fee_rate * float(eticks) * price_step * lqty * c_mult;
                    } else if (intents[io + 0] == 0.0f) {
                        int lvl = int(intents[io + 1] + 0.5f);
                        if (lvl >= 1 && lvl <= level_cap) {
                            float backoff_ms = fmax(cooldown_seconds, reject_backoff_seconds) * 1000.0f;
                            float retry_k = kf + ceil(fmax(backoff_ms, 1.0f) / interval_ms);
                            retry[retry_base + lvl - 1] = retry_k;
                        }
                    } else if (intents[io + 0] == 1.0f && !seen
                               && intents[io + 2] != 0.0f && intents[io + 9] <= 0.5f) {
                        float lot_id = intents[io + 2];
                        for (int j = 0; j < n_lots; ++j) {
                            int lo = lot_base + j * UG_LOT_STRIDE;
                            if (lots[lo + 5] == lot_id && lots[lo + 0] > UG_QTY_EPS) {
                                lots[lo + 6] += 1.0f;
                                break;
                            }
                        }
                    }
                }
                n_intents = write;
            }

            // Exits, then anchor movement (running only, and only before planning).
            bool exit_hit = false;
            if (phase == 0 || phase == 1) {
                if (timeout_seconds > 0.0f
                    && (now_ms - float(started_k) * interval_ms) >= timeout_seconds * 1000.0f) {
                    exit_hit = true;
                }
                if (!exit_hit && stop_type != 0) {
                    float ref = close;
                    bool down_hit = false;
                    bool up_hit = false;
                    if (book_is_long) {
                        if (stop_type == 1 && stop_down_value > 0.0f) down_hit = ref <= anchor - stop_down_value * spacing;
                        else if (stop_type == 2 && stop_down_value > 0.0f) down_hit = ref <= anchor * (1.0f - stop_down_value);
                        else if (stop_type == 3 && stop_down_value > 0.0f) down_hit = ref <= stop_down_value;
                    } else {
                        if (stop_type == 1 && stop_up_value > 0.0f) up_hit = ref >= anchor + stop_up_value * spacing;
                        else if (stop_type == 2 && stop_up_value > 0.0f) up_hit = ref >= anchor * (1.0f + stop_up_value);
                        else if (stop_type == 3 && stop_up_value > 0.0f) up_hit = ref >= stop_up_value;
                    }
                    exit_hit = down_hit || up_hit;
                }
                if (!exit_hit && equity_snapshot > 0.0f
                    && (take_profit_pct > 0.0f || stop_loss_pct > 0.0f)) {
                    float unreal = 0.0f;
                    for (int j = 0; j < n_lots; ++j) {
                        int lo = lot_base + j * UG_LOT_STRIDE;
                        float lq = lots[lo + 0];
                        if (lq <= UG_QTY_EPS) continue;
                        unreal += (sgn * (close - lots[lo + 1]) * lq
                            - fee_rate * close * lq) * c_mult;
                    }
                    float ratio = (ledger_realized + unreal) / equity_snapshot;
                    if (take_profit_pct > 0.0f && ratio >= take_profit_pct) exit_hit = true;
                    if (stop_loss_pct > 0.0f && ratio <= -stop_loss_pct) exit_hit = true;
                }
                if (exit_hit) {
                    phase = 2;
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] == 0.0f) intents[io + 9] = 1.0f;
                    }
                } else if (phase == 0 && move_mode != 0) {
                    float ref = close;
                    float trigger = move_trigger_grids;
                    float proposed = 0.0f;
                    bool have_proposed = false;
                    if (move_mode == 1) {
                        if (book_is_long) {
                            float beyond = ref - (anchor + trigger * spacing);
                            if (beyond > 0.0f) {
                                float steps = fmax(ceil(beyond / spacing), 1.0f);
                                proposed = anchor + steps * spacing;
                                have_proposed = true;
                            }
                        } else {
                            float beyond = (anchor - trigger * spacing) - ref;
                            if (beyond > 0.0f) {
                                float steps = fmax(ceil(beyond / spacing), 1.0f);
                                proposed = anchor - steps * spacing;
                                have_proposed = true;
                            }
                        }
                    } else {
                        float down_levels = book_is_long ? float(levels) : params[bo + 0];
                        float up_levels = book_is_long ? params[bo + 1] : float(levels);
                        bool down = book_is_long && (ref < anchor - (down_levels + trigger) * spacing
                            || (trigger == 0.0f && down_levels > 0.0f && ref <= anchor - down_levels * spacing));
                        bool up = !book_is_long && (ref > anchor + (up_levels + trigger) * spacing
                            || (trigger == 0.0f && up_levels > 0.0f && ref >= anchor + up_levels * spacing));
                        if (down || up) {
                            proposed = ref;
                            have_proposed = true;
                        }
                    }
                    if (have_proposed) {
                        float new_spacing = spacing_type == 1 ? proposed * spacing_value : spacing_value;
                        if (ug_lines_valid(proposed, new_spacing, levels, sgn, qty_value, qty_rule,
                                           qty_multiplier, tp_grids, balance, qty_step,
                                           price_step, min_qty, min_cost, c_mult)
                            && levels >= 1) {
                            generation += 1;
                            anchor = proposed;
                            spacing = new_spacing;
                            entry_burst = (move_mode == 2);
                            for (int i = 0; i < n_intents; ++i) {
                                int io = intent_base + i * UG_INTENT_STRIDE;
                                if (intents[io + 0] == 0.0f && intents[io + 7] != float(generation)) {
                                    intents[io + 9] = 1.0f;
                                }
                            }
                        } else {
                            phase = 1;
                            for (int i = 0; i < n_intents; ++i) {
                                int io = intent_base + i * UG_INTENT_STRIDE;
                                if (intents[io + 0] == 0.0f) intents[io + 9] = 1.0f;
                            }
                        }
                    }
                }
            }

            // Clear last step's emission marks; planning re-marks what rests.
            for (int i = 0; i < n_intents; ++i) {
                intents[intent_base + i * UG_INTENT_STRIDE + 11] = 0.0f;
            }
            flat_emitted = false;

            if (phase == 0) {
                // ---- Plan entries (deployment skipping, gates, caps).
                if (levels > 0) {
                    int max_n = max_active_entries_f <= 0.0f ? levels : int(max_active_entries_f + 0.5f);
                    float cooldown_ms = cooldown_seconds * 1000.0f;
                    bool burst = entry_burst || cooldown_ms == 0.0f;
                    bool gate_open = burst
                        || (now_ms - float(last_entry_k) * interval_ms) >= cooldown_ms;
                    // Live entries: current generation, seen in the snapshot.
                    int live_count = 0;
                    float live_qty = 0.0f;
                    float live_notional = 0.0f;
                    bool cancel_pending = false;
                    float lots_qty = 0.0f;
                    float lots_notional = 0.0f;
                    for (int j = 0; j < n_lots; ++j) {
                        int lo = lot_base + j * UG_LOT_STRIDE;
                        float lq = lots[lo + 0];
                        if (lq <= UG_QTY_EPS) continue;
                        lots_qty += lq;
                        lots_notional += lq * lots[lo + 1];
                    }
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] != 0.0f) continue;
                        if (intents[io + 7] != float(generation)) continue;
                        bool seen = intents[io + 10] > 0.5f;
                        if (!seen) continue;
                        live_count += 1;
                        float rest = fmax(intents[io + 4] - intents[io + 5], 0.0f);
                        live_qty += rest;
                        live_notional += rest * float(int(intents[io + 3] + 0.5f)) * price_step;
                        if (intents[io + 9] > 0.5f) cancel_pending = true;
                    }
                    float twel_cap_ratio = 1.0e30f;
                    if (twel_gate_enabled && twel > 0.0f) {
                        float thr = twel_enforcer_threshold;
                        twel_cap_ratio = (thr > 0.0f && isfinite(thr)) ? twel * fmin(1.0f, thr) : twel;
                    }
                    float fresh_qty = 0.0f;
                    float fresh_notional = 0.0f;
                    int fresh_count = 0;
                    bool activated = false;
                    // Occupied levels for this generation, marked in one scan
                    // instead of rescanning lots/intents per level.
                    int occupied_levels[257];
                    for (int j = 0; j < 257; ++j) occupied_levels[j] = 0;
                    for (int j = 0; j < n_lots; ++j) {
                        int lo = lot_base + j * UG_LOT_STRIDE;
                        if (lots[lo + 0] > UG_QTY_EPS && lots[lo + 4] == float(generation)) {
                            int ol = int(lots[lo + 3] + 0.5f);
                            if (ol >= 1 && ol <= levels) occupied_levels[ol] = 1;
                        }
                    }
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] == 0.0f && intents[io + 7] == float(generation)) {
                            int ol = int(intents[io + 1] + 0.5f);
                            if (ol >= 1 && ol <= levels) occupied_levels[ol] = 1;
                        }
                    }
                    float mult_running = 1.0f;
                    for (int lvl = 1; lvl <= levels; ++lvl) {
                        int ticks = ug_level_ticks(anchor, spacing, lvl, sgn, price_step);
                        float price = float(ticks) * price_step;
                        if (!(sgn * (close - price) > 0.0f)) { mult_running *= qty_multiplier; continue; }
                        if (lvl - 1 < level_cap && retry[retry_base + lvl - 1] > kf) { mult_running *= qty_multiplier; continue; }
                        if (occupied_levels[lvl] != 0) { mult_running *= qty_multiplier; continue; }
                        float qty_base = qty_value;
                        if (qty_rule == 1) qty_base = qty_value / price;
                        else if (qty_rule == 2) qty_base = balance * qty_value / price;
                        float qty = ug_round_down_step(qty_base * mult_running, qty_step);
                        mult_running *= qty_multiplier;
                        if (!ug_qty_ok(qty, price, min_qty, min_cost, c_mult)) continue;
                        if (live_count + fresh_count < max_n) {
                            if (!gate_open && !activated) break;
                            float agg_qty = lots_qty + live_qty + fresh_qty + qty;
                            float agg_not = lots_notional + live_notional + fresh_notional + qty * price;
                            bool fits = true;
                            if (max_position_qty > 0.0f && agg_qty > max_position_qty + UG_QTY_EPS) fits = false;
                            if (max_notional > 0.0f && agg_not > max_notional + 1.0e-6f) fits = false;
                            if (fits && twel_cap_ratio < 1.0e29f && balance > 0.0f
                                && agg_not * c_mult / balance > twel_cap_ratio + 1.0e-12f) fits = false;
                            if (!fits) break;
                            if (n_intents >= intent_cap) {
                                scalars[int(b) * UG_SCALAR_COLS + 9] = -5.0f;
                                return;
                            }
                            int io = intent_base + n_intents * UG_INTENT_STRIDE;
                            intents[io + 0] = 0.0f;
                            intents[io + 1] = float(lvl);
                            intents[io + 2] = 0.0f;
                            intents[io + 3] = float(ticks);
                            intents[io + 4] = qty;
                            intents[io + 5] = 0.0f;
                            intents[io + 6] = kf;
                            intents[io + 7] = float(generation);
                            intents[io + 8] = spacing;
                            intents[io + 9] = 0.0f;
                            intents[io + 10] = 0.0f;
                            intents[io + 11] = 1.0f;
                            n_intents += 1;
                            fresh_qty += qty;
                            fresh_notional += qty * price;
                            fresh_count += 1;
                            activated = true;
                            if (!burst) break;
                        } else if (cancel_pending) {
                            continue;
                        } else {
                            // Replace the farthest live entry with this nearer level.
                            int far_idx = -1;
                            int far_level = -1;
                            for (int i = 0; i < n_intents; ++i) {
                                int io = intent_base + i * UG_INTENT_STRIDE;
                                if (intents[io + 0] != 0.0f) continue;
                                if (intents[io + 7] != float(generation)) continue;
                                if (intents[io + 10] <= 0.5f) continue;
                                if (intents[io + 9] > 0.5f) continue;
                                int il = int(intents[io + 1] + 0.5f);
                                if (il > far_level) { far_level = il; far_idx = i; }
                            }
                            if (far_idx < 0 || lvl >= far_level || (!gate_open && !activated)) {
                                continue;
                            }
                            int fio = intent_base + far_idx * UG_INTENT_STRIDE;
                            float rest = fmax(intents[fio + 4] - intents[fio + 5], 0.0f);
                            float rest_not = rest * float(int(intents[fio + 3] + 0.5f)) * price_step;
                            float agg_qty = lots_qty + (live_qty - rest) + fresh_qty + qty;
                            float agg_not = lots_notional + (live_notional - rest_not) + fresh_notional + qty * price;
                            bool fits = true;
                            if (max_position_qty > 0.0f && agg_qty > max_position_qty + UG_QTY_EPS) fits = false;
                            if (max_notional > 0.0f && agg_not > max_notional + 1.0e-6f) fits = false;
                            if (fits && twel_cap_ratio < 1.0e29f && balance > 0.0f
                                && agg_not * c_mult / balance > twel_cap_ratio + 1.0e-12f) fits = false;
                            if (!fits) break;
                            intents[fio + 9] = 1.0f;
                            live_qty -= rest;
                            live_notional -= rest_not;
                            live_count -= 1;
                            cancel_pending = true;
                            if (n_intents >= intent_cap) {
                                scalars[int(b) * UG_SCALAR_COLS + 9] = -5.0f;
                                return;
                            }
                            int io = intent_base + n_intents * UG_INTENT_STRIDE;
                            intents[io + 0] = 0.0f;
                            intents[io + 1] = float(lvl);
                            intents[io + 2] = 0.0f;
                            intents[io + 3] = float(ticks);
                            intents[io + 4] = qty;
                            intents[io + 5] = 0.0f;
                            intents[io + 6] = kf;
                            intents[io + 7] = float(generation);
                            intents[io + 8] = spacing;
                            intents[io + 9] = 0.0f;
                            intents[io + 10] = 0.0f;
                            intents[io + 11] = 1.0f;
                            n_intents += 1;
                            fresh_qty += qty;
                            fresh_notional += qty * price;
                            fresh_count += 1;
                            activated = true;
                            if (!burst) break;
                        }
                    }
                    if (activated) {
                        last_entry_k = k;
                        entry_burst = false;
                    }
                    // Re-emit live entries that remain advertised.
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] != 0.0f) continue;
                        if (intents[io + 7] != float(generation)) continue;
                        if (intents[io + 10] <= 0.5f) continue;
                        if (intents[io + 9] > 0.5f) continue;
                        float rest = fmax(intents[io + 4] - intents[io + 5], 0.0f);
                        if (rest + UG_QTY_EPS >= min_qty) intents[io + 11] = 1.0f;
                    }
                }
            }

            if (phase == 0 || phase == 1) {
                // ---- Plan take-profits.
                int slots = int(max_active_tp_f + 0.5f);
                if (slots < 0) slots = 0;
                float tp_cooldown_ms = tp_cooldown_seconds * 1000.0f;
                bool tp_gate = !tp_placed_once || tp_cooldown_ms == 0.0f
                    || (now_ms - float(last_tp_k) * interval_ms) >= tp_cooldown_ms;
                bool placed_new = false;
                // Chosen lots: nearest take-profit prices first.
                int chosen[256];
                if (slots > 256) slots = 256;
                int chosen_count = 0;
                for (int pick = 0; pick < slots; ++pick) {
                    int best = -1;
                    float best_key = 0.0f;
                    for (int j = 0; j < n_lots; ++j) {
                        int lo = lot_base + j * UG_LOT_STRIDE;
                        if (lots[lo + 0] <= UG_QTY_EPS || lots[lo + 7] > 0.5f) continue;
                        bool already = false;
                        for (int c = 0; c < chosen_count; ++c) if (chosen[c] == j) { already = true; break; }
                        if (already) continue;
                        float key = sgn * lots[lo + 2];
                        if (best < 0 || key < best_key) { best = j; best_key = key; }
                    }
                    if (best < 0) break;
                    chosen[chosen_count] = best;
                    chosen_count += 1;
                }
                bool replacements_confirmed = true;
                for (int c = 0; c < chosen_count; ++c) {
                    int lo = lot_base + chosen[c] * UG_LOT_STRIDE;
                    float lot_id = lots[lo + 5];
                    bool resting_seen = false;
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] == 1.0f && intents[io + 2] == lot_id
                            && intents[io + 9] <= 0.5f && intents[io + 10] > 0.5f) {
                            resting_seen = true;
                            break;
                        }
                    }
                    if (!resting_seen) replacements_confirmed = false;
                }
                for (int c = 0; c < chosen_count; ++c) {
                    int lo = lot_base + chosen[c] * UG_LOT_STRIDE;
                    float lot_id = lots[lo + 5];
                    int existing = -1;
                    bool resting_seen = false;
                    for (int i = 0; i < n_intents; ++i) {
                        int io = intent_base + i * UG_INTENT_STRIDE;
                        if (intents[io + 0] == 1.0f && intents[io + 2] == lot_id
                            && intents[io + 9] <= 0.5f && intents[io + 10] > 0.5f) {
                            existing = i;
                            resting_seen = true;
                            break;
                        }
                    }
                    if (existing < 0) {
                        for (int i = 0; i < n_intents; ++i) {
                            int io = intent_base + i * UG_INTENT_STRIDE;
                            if (intents[io + 0] == 1.0f && intents[io + 2] == lot_id
                                && intents[io + 9] <= 0.5f
                                && intents[io + 10] <= 0.5f
                                && (now_ms - intents[io + 6] * interval_ms) < UG_INTENT_GRACE_MS) {
                                existing = i;
                                break;
                            }
                        }
                    }
                    if (existing >= 0) {
                        if (resting_seen) {
                            lots[lo + 6] = 0.0f;
                            lots[lo + 7] = 0.0f;
                        }
                        intents[intent_base + existing * UG_INTENT_STRIDE + 11] = 1.0f;
                        continue;
                    }
                    if (lots[lo + 6] >= 5.0f) {
                        lots[lo + 7] = 1.0f;
                        continue;
                    }
                    if (!tp_gate || (placed_new && tp_cooldown_ms > 0.0f)) continue;
                    if (n_intents >= intent_cap) {
                        scalars[int(b) * UG_SCALAR_COLS + 9] = -5.0f;
                        return;
                    }
                    int tticks = int(lots[lo + 2] / price_step + 0.5f);
                    int io = intent_base + n_intents * UG_INTENT_STRIDE;
                    intents[io + 0] = 1.0f;
                    intents[io + 1] = lots[lo + 3];
                    intents[io + 2] = lot_id;
                    intents[io + 3] = float(tticks);
                    intents[io + 4] = lots[lo + 0];
                    intents[io + 5] = 0.0f;
                    intents[io + 6] = kf;
                    intents[io + 7] = lots[lo + 4];
                    intents[io + 8] = spacing;
                    intents[io + 9] = 0.0f;
                    intents[io + 10] = 0.0f;
                    intents[io + 11] = 1.0f;
                    n_intents += 1;
                    placed_new = true;
                    tp_placed_once = true;
                    last_tp_k = k;
                }
                // Displaced take-profits: kept resting while replacements are
                // unconfirmed, cancelled once every chosen lot rests seen.
                for (int i = 0; i < n_intents; ++i) {
                    int io = intent_base + i * UG_INTENT_STRIDE;
                    if (intents[io + 0] != 1.0f) continue;
                    if (intents[io + 9] > 0.5f) continue;
                    float lot_id = intents[io + 2];
                    bool is_chosen = false;
                    int lot_idx = -1;
                    for (int c = 0; c < chosen_count; ++c) {
                        if (lots[lot_base + chosen[c] * UG_LOT_STRIDE + 5] == lot_id) {
                            is_chosen = true;
                            lot_idx = chosen[c];
                            break;
                        }
                    }
                    if (is_chosen) continue;
                    bool lot_alive = false;
                    for (int j = 0; j < n_lots; ++j) {
                        if (lots[lot_base + j * UG_LOT_STRIDE + 5] == lot_id
                            && lots[lot_base + j * UG_LOT_STRIDE + 0] > UG_QTY_EPS) {
                            lot_alive = true;
                            break;
                        }
                    }
                    (void)lot_idx;
                    if (!lot_alive) continue;
                    if (!replacements_confirmed) {
                        intents[io + 11] = 1.0f;
                    } else if (tp_gate) {
                        intents[io + 9] = 1.0f;
                    }
                }
            } else if (phase == 2) {
                // ---- Closing: flatten at the touch, then stop when flat.
                if (psize > UG_QTY_EPS) {
                    flat_ticks = book_is_long ? int(floor(close / price_step + 1.0e-9f))
                                              : int(ceil(close / price_step - 1.0e-9f));
                    flat_qty = psize;
                    flat_emitted = true;
                }
                bool any_lots = false;
                for (int j = 0; j < n_lots; ++j) {
                    if (lots[lot_base + j * UG_LOT_STRIDE + 0] > UG_QTY_EPS) { any_lots = true; break; }
                }
                if (!any_lots && n_intents == 0) phase = 3;
            }
        }

        // ---- Equity and daily accounting.
        float unrealized = psize > 0.0f ? sgn * (close - pprice) * psize * c_mult : 0.0f;
        float equity = balance + unrealized;
        bool active = eq_started && alive;
        if (active) {
            if (first_eq_k < 0.0f) first_eq_k = kf;
            last_eq_k = kf;
            if (any_fill) {
                int bucket = int((kf - first_eq_k) * interval_ms / 86400000.0f);
                if (bucket != last_active_fill_day) {
                    fills_active_days_count += 1.0f;
                    last_active_fill_day = bucket;
                }
            }
            bool liq = balance <= 0.0f || equity <= liq_floor;
            float eqf = liq ? liq_floor : equity;
            if (eqf >= account_peak) {
                if (account_peak_k >= 0.0f) {
                    account_recovery_max_min = fmax(account_recovery_max_min, kf - account_peak_k);
                }
                account_peak = eqf;
                account_peak_k = kf;
            }
            if (eqf > run_peak) {
                if (last_high_k >= 0.0f) {
                    recovery_max_min = fmax(recovery_max_min, kf - last_high_k);
                }
                last_high_k = kf;
                run_peak = eqf;
            }
            float dd = fmax((run_peak - eqf) / fmax(fabs(run_peak), 1.0e-12f), 0.0f);
            max_dd = fmax(max_dd, dd);
            day_end = eqf;
            day_min = fmin(day_min, eqf);
            day_dd = fmax(day_dd, dd);
            day_touched = true;
            if (!liq) {
                float twe = fabs(psize * pprice * c_mult / fmax(balance, 1.0e-12f));
                exposure_samples += 1.0f;
                exposure_mean += (twe - exposure_mean) / exposure_samples;
                exposure_max = fmax(exposure_max, twe);
            }
            if (liq) {
                liq_day = di;
                alive = false;
            }
        }
    }

    if (day_touched && cur_day >= 0 && cur_day < D) {
        int o = (int(b) * D + cur_day) * UG_DAILY_COLS;
        daily[o + 0] = day_end;
        daily[o + 1] = day_min;
        daily[o + 2] = day_dd;
        daily[o + 3] = day_volume;
        daily[o + 4] = day_has_fill;
        daily[o + 5] = balance - day_start_balance;
        daily[o + 6] = balance;
        daily[o + 7] = day_fill_count;
    }

    if (pos_open_k >= 0.0f && last_eq_k >= 0.0f) {
        float held = last_eq_k - pos_open_k;
        held_max_min = fmax(held_max_min, held);
        held_sum_min += held;
        held_sum_sq_min += held * held;
        held_count += 1.0f;
    }
    if (position_last_fill_k >= 0.0f && last_eq_k >= 0.0f) {
        position_unchanged_max_min = fmax(
            position_unchanged_max_min, last_eq_k - position_last_fill_k);
    }
    if (pnl_recovery_peak_k >= 0.0f && last_eq_k >= 0.0f) {
        pnl_recovery_max_min = fmax(pnl_recovery_max_min, last_eq_k - pnl_recovery_peak_k);
    }
    if (account_peak_k >= 0.0f && last_eq_k >= 0.0f) {
        account_recovery_max_min = fmax(account_recovery_max_min, last_eq_k - account_peak_k);
    }

    int so = int(b) * UG_SCALAR_COLS;
    scalars[so + 0] = max_dd;
    scalars[so + 1] = held_max_min * interval_ms;
    scalars[so + 2] = gap_max_min * interval_ms;
    scalars[so + 3] = first_fill_k >= 0.0f ? first_fill_k * interval_ms : -1.0f;
    scalars[so + 4] = last_fill_k >= 0.0f ? last_fill_k * interval_ms : -1.0f;
    scalars[so + 5] = recovery_max_min * interval_ms;
    scalars[so + 6] = last_high_k >= 0.0f ? last_high_k * interval_ms : -1.0f;
    scalars[so + 7] = first_eq_k >= 0.0f ? first_eq_k * interval_ms : -1.0f;
    scalars[so + 8] = last_eq_k >= 0.0f ? last_eq_k * interval_ms : -1.0f;
    scalars[so + 9] = float(liq_day);
    scalars[so + 10] = balance;
    scalars[so + 11] = book_is_long ? psize : 0.0f;
    scalars[so + 12] = book_is_long ? pprice : 0.0f;
    scalars[so + 13] = alive ? 1.0f : 0.0f;
    scalars[so + 14] = psize > 0.0f ? 1.0f : 0.0f;
    scalars[so + 15] = book_is_long ? 0.0f : psize;
    scalars[so + 16] = book_is_long ? 0.0f : pprice;
    scalars[so + 17] = 0.0f;
    scalars[so + 41] = profit_sum;
    scalars[so + 42] = loss_sum;
    scalars[so + 43] = position_unchanged_max_min * interval_ms;
    scalars[so + 44] = (book_is_long && entry_initial_seen) ? entry_initial_pct : 0.0f;
    scalars[so + 45] = (!book_is_long && entry_initial_seen) ? entry_initial_pct : 0.0f;
    scalars[so + 46] = exposure_max;
    scalars[so + 47] = exposure_mean;
    scalars[so + 48] = fill_count;
    scalars[so + 49] = fill_count_entry;
    scalars[so + 50] = book_is_long ? fill_count_long : 0.0f;
    scalars[so + 51] = fills_active_days_count;
    scalars[so + 52] = pnl_recovery_max_min * interval_ms;
    scalars[so + 53] = held_sum_min * interval_ms;
    scalars[so + 54] = held_count;
    scalars[so + 55] = account_recovery_max_min * interval_ms;
    scalars[so + 56] = book_is_long ? profit_sum : 0.0f;
    scalars[so + 57] = book_is_long ? loss_sum : 0.0f;
    scalars[so + 58] = book_is_long ? 0.0f : profit_sum;
    scalars[so + 59] = book_is_long ? 0.0f : loss_sum;
    scalars[so + UG_SCALAR_COLS - 2] = held_sum_sq_min
        * (interval_ms / 3600000.0f) * (interval_ms / 3600000.0f);
    scalars[so + UG_SCALAR_COLS - 1] = gap_sum_squared_hours;
}

kernel void passivbot_universal_grid(
    constant float* bars,
    constant int* flags,
    constant float* params,
    constant float* settings,
    constant int* sizes,
    device float* lots,
    device float* intents,
    device float* retry,
    device float* daily,
    device float* scalars,
    device int* gap_hist,
    uint b [[thread_position_in_grid]]
) {
    passivbot_universal_grid_impl(
        bars, flags, params, settings, sizes, lots, intents, retry,
        daily, scalars, gap_hist, b
    );
}
