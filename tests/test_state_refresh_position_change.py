"""Fills must keep up with position changes or the grid ledger halts for good.

A take-profit that fills between two minute boundaries leaves the kernel
reconciling an exchange-flat position against a still-open ledger lot. It
reports ``position_mismatch``, parks the ledger in ``Halted``, and that state
never returns to ``Running`` — not even across a restart, because only a fresh
ledger re-initialises it.
"""

from live.freshness import FreshnessLedger
from live import state_refresh
from live.state_refresh import (
    authoritative_staged_refresh_plan,
    staged_fills_refresh_forced,
)


class _Bot:
    def __init__(self, ledger, strategy_kind="universal_grid"):
        self.freshness_ledger = ledger
        self.config = {"live": {"strategy_kind": strategy_kind}}
        self._authoritative_pending_confirmations = {}
        self._authoritative_refresh_plan_surfaces = set()
        self.prefetch_calls = []
        self.pnl_sources = []
        self.pnl_error = None

    def _fill_history_coverage_ready(self):
        return True

    def _staged_fills_refresh_due(self):
        return state_refresh.staged_fills_refresh_due(self)

    def _staged_fills_can_prefetch_routine(self):
        return True

    def _schedule_routine_fill_refresh_prefetch(self, *, reason):
        self.prefetch_calls.append(reason)
        return True

    async def update_pnls(self, *, source="direct", since_ms=None):
        self.pnl_sources.append(source)
        if self.pnl_error is not None:
            raise self.pnl_error
        return True


def _ledger_with_fresh_fills(position_signature):
    """Build a ledger whose fills just refreshed inside the current minute."""
    now_ms = state_refresh._utc_ms()
    ledger = FreshnessLedger(now_ms=now_ms)
    ledger.begin_epoch(now_ms=now_ms)
    ledger.stamp("positions", position_signature, now_ms=now_ms)
    ledger.stamp("fills", ("fill-1",), now_ms=now_ms)
    return ledger, now_ms


def test_forced_false_without_ledger():
    assert staged_fills_refresh_forced(_Bot(None)) is False


def test_forced_false_when_fills_never_refreshed():
    ledger = FreshnessLedger(now_ms=1000)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=1000)
    assert staged_fills_refresh_forced(_Bot(ledger)) is False


def test_forced_false_when_positions_unchanged():
    ledger, _ = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    assert staged_fills_refresh_forced(_Bot(ledger)) is False


def test_forced_true_when_positions_moved_after_fills():
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    assert staged_fills_refresh_forced(_Bot(ledger)) is True


def test_forced_false_once_fills_catch_up():
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    ledger.stamp("fills", ("fill-1", "fill-2"), now_ms=now_ms + 600)
    assert staged_fills_refresh_forced(_Bot(ledger)) is False


def test_plan_keeps_fills_blocking_when_positions_moved():
    """Routine fills are not due yet, but a position change forces them."""
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    bot = _Bot(ledger)

    assert bot._staged_fills_refresh_due() is False  # still inside the minute
    plan = authoritative_staged_refresh_plan(bot)

    assert "fills" in plan
    assert bot.prefetch_calls == []


def test_plan_defers_fills_when_positions_are_stable():
    ledger, _ = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    bot = _Bot(ledger)

    plan = authoritative_staged_refresh_plan(bot)

    # Routine fills already refreshed inside this minute: neither blocking nor
    # prefetch, exactly the behaviour that used to let a TP fill go unbooked.
    assert "fills" not in plan
    assert bot.prefetch_calls == []


def test_plan_open_orders_only_cohort_still_carries_forced_fills():
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    bot = _Bot(ledger)
    bot._authoritative_pending_confirmations = {"open_orders": object()}

    plan = authoritative_staged_refresh_plan(bot)

    assert plan == {"open_orders", "fills"}


def test_forced_not_applied_to_trailing_martingale():
    """Only universal_grid halts on a stale fill cache. Forcing a fills fetch
    on every position change for other strategies would just multiply
    settle-blocked refresh failures."""
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    assert staged_fills_refresh_forced(_Bot(ledger, "trailing_martingale")) is False
    # And the plan falls back to the routine minute-boundary behaviour.
    bot = _Bot(ledger, "trailing_martingale")
    plan = authoritative_staged_refresh_plan(bot)
    assert "fills" not in plan


def test_planner_requires_fills_for_universal_grid_even_without_pnl_consumers():
    """The S4 configuration (HSL/unstuck/cooldown all off) makes
    `_required_fill_history_start_ms` return False, which used to drop
    "fills" from the planner's required surfaces. The kernel then stepped
    against a stale fill cache and halted terminally. universal_grid must
    keep the surface so the post-position-change confirmation is enforced
    at planning time, before the ledger is persisted."""
    from live.planning_gates import staged_planner_required_surfaces

    class _PlannerBot:
        def __init__(self, strategy_kind):
            self.config = {
                "live": {
                    "strategy_kind": strategy_kind,
                    "pnls_max_lookback_days": 7.0,
                }
            }

        def get_exchange_time(self):
            return 1_700_000_000_000

        def _required_fill_history_start_ms(self, now_ms, *, pnl_start_ms):
            return False, None

    ug = staged_planner_required_surfaces(_PlannerBot("universal_grid"))
    assert "fills" in ug
    tm = staged_planner_required_surfaces(_PlannerBot("trailing_martingale"))
    assert "fills" not in tm


class _IncidentBot:
    """Minimal bot wired to the real planning-gate functions and ledger."""

    def __init__(self, ledger, strategy_kind="universal_grid"):
        self.freshness_ledger = ledger
        self.config = {
            "live": {
                "strategy_kind": strategy_kind,
                "pnls_max_lookback_days": 7.0,
            }
        }
        self._authoritative_pending_confirmations = {}

    def get_exchange_time(self):
        return 1_700_000_000_000

    def _required_fill_history_start_ms(self, now_ms, *, pnl_start_ms):
        # The S4 shape: every PnL consumer off.
        return False, None

    def _ensure_freshness_ledger(self):
        return self.freshness_ledger

    def _staged_planner_required_surfaces(self, *, include_market_snapshot=True):
        from live.planning_gates import staged_planner_required_surfaces

        return staged_planner_required_surfaces(
            self, include_market_snapshot=include_market_snapshot
        )

    def _staged_planner_surface_min_epochs(self, required):
        from live.planning_gates import staged_planner_surface_min_epochs

        return staged_planner_surface_min_epochs(self, required)


def _stamp_account_cohort(ledger, now_ms, *, positions_sig, fills_sig=None):
    ledger.stamp("balance", ("bal", now_ms), now_ms=now_ms)
    ledger.stamp("positions", positions_sig, now_ms=now_ms)
    ledger.stamp("open_orders", ("orders", now_ms), now_ms=now_ms)
    if fills_sig is not None:
        ledger.stamp("fills", fills_sig, now_ms=now_ms)


def test_incident_timeline_planner_defers_until_fills_confirm_position_change():
    """Replay 2026-12-13 18:23 at the planning gate.

    A take-profit fills, positions come back flat, but the fill cache has not
    booked it yet. Planning must defer (ok=False, fills missing) instead of
    stepping the kernel against the stale cache, and may proceed once a
    post-change fills confirmation lands. Before the fix this passed the
    gate for universal_grid exactly when no PnL consumer needed fills.
    """
    from live.planning_gates import staged_planner_precondition_state

    t0 = 1_700_000_000_000
    ledger = FreshnessLedger(now_ms=t0)
    bot = _IncidentBot(ledger)

    # Epoch 1: long 0.013 open, entry fill booked, everything fresh.
    ledger.begin_epoch(now_ms=t0)
    _stamp_account_cohort(
        ledger, t0, positions_sig=(("BTC", "long", 0.013, 47533.9),),
        fills_sig=(("entry",),),
    )
    ok, _ = staged_planner_precondition_state(bot, include_market_snapshot=False)
    assert ok is True

    # Epoch 2: TP filled on the venue; positions flat; fills not refreshed.
    # `_finalize_authoritative_refresh_consistency` demands every surface
    # again at the next epoch.
    ledger.begin_epoch(now_ms=t0 + 26_000)
    _stamp_account_cohort(
        ledger, t0 + 26_000, positions_sig=(("BTC", "long", 0.0, 0.0),)
    )
    bot._authoritative_pending_confirmations = {
        surface: ledger.epoch + 1
        for surface in ("balance", "positions", "open_orders", "fills")
    }
    ok, details = staged_planner_precondition_state(
        bot, include_market_snapshot=False
    )
    assert ok is False, "kernel must not step before fills confirm the flat position"
    assert "fills" in details["missing"]

    # Epoch 3: the confirmation cohort lands, including the TP fill.
    ledger.begin_epoch(now_ms=t0 + 35_000)
    _stamp_account_cohort(
        ledger, t0 + 35_000, positions_sig=(("BTC", "long", 0.0, 0.0),),
        fills_sig=(("entry", "tp"),),
    )
    ok, details = staged_planner_precondition_state(
        bot, include_market_snapshot=False
    )
    assert ok is True, details


def test_incident_timeline_trailing_martingale_is_not_gated_on_fills():
    """Same ledger shape, trailing_martingale: no fills gate. The deferral is
    a universal_grid requirement, not a host-wide behaviour change."""
    from live.planning_gates import staged_planner_precondition_state

    t0 = 1_700_000_000_000
    ledger = FreshnessLedger(now_ms=t0)
    bot = _IncidentBot(ledger, strategy_kind="trailing_martingale")
    ledger.begin_epoch(now_ms=t0)
    _stamp_account_cohort(
        ledger, t0, positions_sig=(("BTC", "long", 0.013, 47533.9),),
        fills_sig=(("entry",),),
    )
    ledger.begin_epoch(now_ms=t0 + 26_000)
    _stamp_account_cohort(
        ledger, t0 + 26_000, positions_sig=(("BTC", "long", 0.0, 0.0),)
    )
    bot._authoritative_pending_confirmations = {"fills": ledger.epoch + 1}
    ok, details = staged_planner_precondition_state(
        bot, include_market_snapshot=False
    )
    assert ok is True, details


def test_position_change_at_second_05_does_not_wait_for_next_minute(monkeypatch):
    """Worst case of the old routine: fills refreshed at :00, TP fills at :05.

    Routine refresh would not fetch fills again until the next minute
    boundary (~55s). The forced plan must fetch them in the blocking cohort
    immediately, without scheduling a background prefetch instead.
    """
    base_ms = 1_700_000_040_000  # aligned to a minute boundary below
    assert base_ms % 60_000 == 0
    monkey_now = base_ms + 5_000
    monkeypatch.setattr(state_refresh, "_utc_ms", lambda: monkey_now)

    ledger = FreshnessLedger(now_ms=base_ms)
    ledger.begin_epoch(now_ms=base_ms)
    ledger.stamp("positions", (("BTC", "long", 0.013, 47533.9),), now_ms=base_ms)
    ledger.stamp("fills", (("entry",),), now_ms=base_ms)
    ledger.begin_epoch(now_ms=monkey_now)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=monkey_now)
    bot = _Bot(ledger)
    assert state_refresh.staged_fills_refresh_due(bot) is False
    plan = authoritative_staged_refresh_plan(bot)
    assert "fills" in plan
    assert bot.prefetch_calls == []


def test_settle_window_blocks_fetch_ready_but_forced_stays_armed():
    """The 5s settle is observation scheduling, not a completeness proof.

    While settling, fills fetches are refused (so the planner deferral in the
    timeline test above is what protects the kernel), but the forced flag
    must stay armed so the first post-settle cycle fetches immediately
    instead of falling back to the routine schedule.
    """
    from live.position_fill_sync import PositionFillSync

    clock = {"now": 100.0}
    sync = PositionFillSync(clock=lambda: clock["now"])
    key = ("BTC/USDC:USDC", "long")
    sync.observe({key: (0.013, 47533.9)})
    assert sync.fetch_ready() is True

    ledger, now_ms = _ledger_with_fresh_fills(((("BTC", "long", 0.013, 47533.9)),))
    ledger.begin_epoch(now_ms=now_ms + 500)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    bot = _Bot(ledger)

    sync.observe({key: (0.0, 0.0)})
    assert sync.fetch_ready() is False
    assert staged_fills_refresh_forced(bot) is True

    clock["now"] = 104.9
    assert sync.fetch_ready() is False
    assert staged_fills_refresh_forced(bot) is True

    clock["now"] = 105.0
    assert sync.fetch_ready() is True
    # Still forced: releasing the settle gate does not book any fill by
    # itself; only the fetch the forced plan schedules does.
    assert staged_fills_refresh_forced(bot) is True


def test_forced_same_epoch_fills_stamped_before_position_change():
    """Same-epoch ordering: fills fetched first, positions change landed
    later in the same cohort. fills_epoch == changed_epoch, so a plain `>`
    comparison misses it; changed_ms vs fills.updated_ms still forces."""
    ledger, now_ms = _ledger_with_fresh_fills((("BTC", "long", 0.013, 47533.9),))
    # Still epoch 1: fills were stamped at now_ms; the position change lands
    # 500ms later within the same epoch (concurrent capture order).
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=now_ms + 500)
    bot = _Bot(ledger)
    assert staged_fills_refresh_forced(bot) is True
    # Once fills catch up after the change, the force releases.
    ledger.stamp("fills", (("fill-1", "fill-2"),), now_ms=now_ms + 600)
    assert staged_fills_refresh_forced(bot) is False


def test_finalize_requests_fills_confirmation_when_positions_move(monkeypatch):
    """Drive the real `_finalize_authoritative_refresh_consistency` instead of
    hand-seeding pending: positions changed this epoch while fills were not
    refreshed (or refreshed but unchanged) must escalate to a full
    confirmation request; fills changed in-cohort must not."""
    from passivbot import Passivbot

    def make_bot():
        bot = Passivbot.__new__(Passivbot)
        ledger = FreshnessLedger(now_ms=1000)
        bot._ensure_freshness_ledger = lambda: ledger
        bot._local_order_open_orders_confirmed = lambda: True
        requested = []
        bot._request_authoritative_confirmation = (
            lambda surfaces, **kwargs: requested.append(set(surfaces))
        )
        return bot, ledger, requested

    # Positions moved, fills not in the refreshed cohort -> request all.
    bot, ledger, requested = make_bot()
    ledger.begin_epoch(now_ms=1000)
    ledger.stamp("positions", (("BTC", "long", 0.013, 1.0),), now_ms=1000)
    ledger.stamp("fills", (("entry",),), now_ms=1000)
    ledger.begin_epoch(now_ms=2000)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=2000)
    Passivbot._finalize_authoritative_refresh_consistency(
        bot, {"balance", "positions", "open_orders"}
    )
    assert requested == [{"balance", "positions", "open_orders", "fills"}]

    # Fills refreshed but signature unchanged (partial booking): the fill
    # that flattened the position is still missing -> request again.
    bot, ledger, requested = make_bot()
    ledger.begin_epoch(now_ms=1000)
    ledger.stamp("positions", (("BTC", "long", 0.013, 1.0),), now_ms=1000)
    ledger.stamp("fills", (("entry",),), now_ms=1000)
    ledger.begin_epoch(now_ms=2000)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=2000)
    ledger.stamp("fills", (("entry",),), now_ms=2100)
    Passivbot._finalize_authoritative_refresh_consistency(
        bot, {"balance", "positions", "open_orders", "fills"}
    )
    assert requested == [{"balance", "positions", "open_orders", "fills"}]

    # Fills changed in the same cohort as positions: cohort is sufficient.
    bot, ledger, requested = make_bot()
    ledger.begin_epoch(now_ms=1000)
    ledger.stamp("positions", (("BTC", "long", 0.013, 1.0),), now_ms=1000)
    ledger.stamp("fills", (("entry",),), now_ms=1000)
    ledger.begin_epoch(now_ms=2000)
    ledger.stamp("positions", (("BTC", "long", 0.0, 0.0),), now_ms=2000)
    ledger.stamp("fills", (("entry", "tp"),), now_ms=2100)
    Passivbot._finalize_authoritative_refresh_consistency(
        bot, {"balance", "positions", "open_orders", "fills"}
    )
    assert requested == []


def test_fills_failure_in_blocking_plan_sets_reason_and_logs_error_for_ug(caplog):
    """P0 regression: with every PnL consumer off, a failing blocking fills
    fetch must still name the block reason and surface an ERROR, not freeze
    silently behind a throttled INFO defer."""
    import asyncio
    import logging

    class _FailsBot:
        def __init__(self, strategy_kind):
            self.config = {"live": {"strategy_kind": strategy_kind}}
            self._last_authoritative_block_reason = "unset"
            self._last_fill_refresh_block_reason = None
            self._authoritative_refresh_plan_surfaces = set()

        def _authoritative_staged_refresh_plan(self):
            return {"fills"}

        async def _fetch_authoritative_state_staged_snapshot(self, plan):
            return {"pnls_ok": False, "pending_pnl_count": 0, "degraded_pnl_count": 0}

        def _live_risk_uses_authoritative_pnl(self):
            return False

        def _staged_planner_required_surfaces(self, *, include_market_snapshot=True):
            from live.planning_gates import staged_planner_required_surfaces

            return staged_planner_required_surfaces(
                self, include_market_snapshot=include_market_snapshot
            )

        def get_exchange_time(self):
            return 1_700_000_000_000

        def _required_fill_history_start_ms(self, now_ms, *, pnl_start_ms):
            return False, None

    bot = _FailsBot("universal_grid")
    # staged_planner_required_surfaces reads bot.config["live"] lookback.
    bot.config["live"]["pnls_max_lookback_days"] = 7.0
    with caplog.at_level(logging.ERROR):
        ok = asyncio.run(state_refresh.refresh_authoritative_state_staged(bot))
    assert ok is False
    assert bot._last_authoritative_block_reason == "fills_unavailable"
    assert "[fills] blocking fills refresh failed" in caplog.text

    # A bot that does not consume fills keeps the old quiet behaviour.
    tm = _FailsBot("trailing_martingale")
    tm.config["live"]["pnls_max_lookback_days"] = 7.0
    caplog.clear()
    with caplog.at_level(logging.ERROR):
        ok = asyncio.run(state_refresh.refresh_authoritative_state_staged(tm))
    assert ok is False
    assert tm._last_authoritative_block_reason is None
    assert "[fills] blocking fills refresh failed" not in caplog.text


def test_fills_freeze_escalates_into_error_budget_after_60s(monkeypatch):
    """A blocking fills failure older than any legitimate settle must count
    toward the hourly error budget (restart_bot_on_too_many_errors), not sit
    invisible at errors_1h=0 forever. Settle-length failures (<60s) do not
    escalate."""
    import asyncio

    clock = {"now": 1_700_000_000_000}
    monkeypatch.setattr(state_refresh, "_utc_ms", lambda: clock["now"])

    class _FreezeBot:
        def __init__(self):
            self.config = {"live": {"strategy_kind": "universal_grid"}}
            self._last_authoritative_block_reason = None
            self._last_fill_refresh_block_reason = None
            self.escalations = 0

        def _authoritative_staged_refresh_plan(self):
            return {"fills"}

        async def _fetch_authoritative_state_staged_snapshot(self, plan):
            return {"pnls_ok": False, "pending_pnl_count": 0, "degraded_pnl_count": 0}

        def _live_risk_uses_authoritative_pnl(self):
            return False

        async def restart_bot_on_too_many_errors(self):
            self.escalations += 1

    bot = _FreezeBot()
    ok = asyncio.run(state_refresh.refresh_authoritative_state_staged(bot))
    assert ok is False and bot.escalations == 0

    clock["now"] += 30_000  # settle-length failure: still no escalation
    asyncio.run(state_refresh.refresh_authoritative_state_staged(bot))
    assert bot.escalations == 0

    clock["now"] += 31_000  # 61s continuous: escalate exactly once
    asyncio.run(state_refresh.refresh_authoritative_state_staged(bot))
    assert bot.escalations == 1

    clock["now"] += 10_000  # throttled: no second escalation yet
    asyncio.run(state_refresh.refresh_authoritative_state_staged(bot))
    assert bot.escalations == 1


def test_hsl_history_failure_escalates_in_production_path(monkeypatch):
    """The live loop never calls the staged refresh; it reaches fills via
    hsl_live._refresh_history -> update_pnls. The freeze escalation must
    live there (a staged-only fix is dead code), with success clearing the
    continuous-failure tracker."""
    import asyncio

    import utils
    from live.hsl_live import Owner

    clock = {"now": 1_700_000_000_000}
    monkeypatch.setattr(utils, "utc_ms", lambda: clock["now"])

    class _ProdBot:
        def __init__(self):
            self.ready = False
            self.escalations = 0
            self.confirmations = []

        async def update_pnls(self, *, source="direct", **kwargs):
            return self.ready

        def _request_authoritative_confirmation(self, surfaces):
            self.confirmations.append(set(surfaces))

        async def restart_bot_on_too_many_errors(self):
            self.escalations += 1

    bot = _ProdBot()
    owner = Owner.__new__(Owner)
    owner.bot = bot

    assert asyncio.run(owner._refresh_history({})) is False
    assert bot.escalations == 0
    clock["now"] += 61_000
    assert asyncio.run(owner._refresh_history({})) is False
    assert bot.escalations == 1, "production fills failure must enter the error budget"

    # A successful refresh clears the tracker: the next failure starts a
    # fresh 60s window instead of escalating immediately.
    bot.ready = True
    assert asyncio.run(owner._refresh_history({})) is True
    bot.ready = False
    clock["now"] += 5_000
    assert asyncio.run(owner._refresh_history({})) is False
    assert bot.escalations == 1
