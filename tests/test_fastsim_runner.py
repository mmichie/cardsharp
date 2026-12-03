"""Tests for the fastsim run surface (engine resolution and fallback).

Unlike tests/test_fastsim_core.py, most of this file does NOT require the
Rust extension: resolution policy and the Python fallback path must work
on a pure-Python install, which is exactly what the main CI job runs.
"""

import logging
import os

import pytest

os.environ["BLACKJACK_DISABLE_LOGGING"] = "1"

from cardsharp.blackjack.decision_logger import decision_logger  # noqa: E402
from cardsharp.blackjack.rules import Rules  # noqa: E402
from cardsharp.blackjack.strategy import (  # noqa: E402
    AggressiveStrategy,
    BasicStrategy,
    CountingStrategy,
    MartingaleStrategy,
)
from cardsharp.fastsim import (  # noqa: E402
    CORE_AVAILABLE,
    resolve_engine,
    simulate,
    strategy_is_encodable,
)

decision_logger.set_level(logging.ERROR)

needs_core = pytest.mark.skipif(
    not CORE_AVAILABLE, reason="cardsharp-core extension not built"
)


def make_rules(**overrides):
    kwargs = dict(
        num_decks=6,
        dealer_peek=True,
        allow_double_after_split=True,
        min_bet=10,
        max_bet=1000,
        penetration=0.75,
        dealer_hit_soft_17=True,
    )
    kwargs.update(overrides)
    return Rules(**kwargs)


# --- Rules-surface tripwire (beads-366) -------------------------------------
#
# The one silent drift path between engines: a field added to the Python
# Rules that the facade neither maps nor refuses would be honored by the
# reference engine and silently ignored by the core. Every Rules field
# must therefore be classified below. A new field fails this test until
# someone decides: map it (port the behavior to the core), refuse it
# (resolve_engine falls back with a reason), or prove it inert and add a
# parity fuzz config exercising it.

CORE_MAPPED = {
    "blackjack_payout",
    "dealer_hit_soft_17",
    "allow_split",
    "allow_double_down",
    "allow_insurance",
    "allow_surrender",
    "allow_early_surrender",
    "allow_double_after_split",
    "allow_resplitting",
    "dealer_peek",
    "num_decks",
    "min_bet",
    "max_bet",
    "max_splits",
    "insurance_payout",
    "five_card_charlie",
    "penetration",
    "burn_cards",
    "resplit_aces",
    "hit_split_aces",
    "allow_obo",
    "use_csm",
    "double_on",
}

CORE_REFUSED = {
    "variant",  # classic only; rules_kwargs raises otherwise
}

# Fields proven to have no effect on classic strategy-driven rounds; each
# claim is exercised by a dedicated parity fuzz config in
# tests/test_fastsim_parity.py so it cannot rot silently.
ENGINE_INERT = {
    "allow_late_surrender": "only read by Rules.can_surrender's non-variant "
    "fallback, which is dead under the classic action validator",
    "time_limit": "only read on the IOInterface (interactive) decision path, "
    "never when a strategy decides",
    "bonus_payouts": "the classic variant's payout calculator bypasses the "
    "bonus-combination branch entirely",
}


def rules_surface():
    import inspect

    init_params = set(inspect.signature(Rules.__init__).parameters) - {"self"}
    return init_params | set(Rules().to_dict().keys())


def test_every_rules_field_is_classified_for_the_fast_core():
    surface = rules_surface()
    classified = CORE_MAPPED | CORE_REFUSED | set(ENGINE_INERT)
    unclassified = surface - classified
    assert not unclassified, (
        f"New Rules field(s) {sorted(unclassified)} are not classified for "
        f"the fast core. Decide: add to CORE_MAPPED (and port the behavior "
        f"to cardsharp_core + rules_kwargs + parity coverage), CORE_REFUSED "
        f"(and make rules_kwargs/resolve_engine reject it), or ENGINE_INERT "
        f"(with proof and a parity fuzz config)."
    )
    stale = classified - surface
    assert not stale, f"Classified field(s) {sorted(stale)} no longer exist on Rules"


def test_core_mapped_set_matches_rules_kwargs_output():
    from cardsharp.fastsim import rules_kwargs

    assert set(rules_kwargs(make_rules())) == CORE_MAPPED


# -----------------------------------------------------------------------------


def test_python_engine_can_be_requested_explicitly():
    choice = resolve_engine(make_rules(), BasicStrategy(), requested="python")
    assert not choice.use_core


def test_counting_strategy_is_encodable():
    assert strategy_is_encodable(CountingStrategy(num_decks=6))


@needs_core
def test_martingale_runs_on_the_cpu_core():
    strategy = MartingaleStrategy()
    assert strategy_is_encodable(strategy)
    assert resolve_engine(make_rules(), strategy).use_core
    with pytest.raises(RuntimeError, match="Martingale requires the CPU core"):
        resolve_engine(make_rules(), strategy, requested="gpu")


@needs_core
def test_seeded_martingale_is_identical_across_thread_counts():
    rules = make_rules(max_bet=160)
    rounds = 251_000  # Beyond a normal Rust shard boundary.
    options = dict(seed=45, n_players=2, needs_per_round=True, engine="fast")
    single = simulate(rules, MartingaleStrategy(), rounds, threads=1, **options)
    parallel = simulate(rules, MartingaleStrategy(), rounds, threads=2, **options)
    assert single.stats.report() == parallel.stats.report()
    assert single.round_earnings == parallel.round_earnings
    assert single.stats.n_rounds == rounds
    assert single.stats.bet_M2 > 0


@needs_core
def test_cv_runs_on_the_cpu_core_for_single_and_multi_seat_tables():
    rules, strategy = make_rules(), BasicStrategy()
    assert resolve_engine(rules, strategy, needs_cv=True).use_core
    assert resolve_engine(rules, strategy, needs_cv=True, n_players=2).use_core
    with pytest.raises(RuntimeError, match="control variates require the CPU core"):
        resolve_engine(rules, strategy, requested="gpu", needs_cv=True, n_players=2)


@needs_core
def test_multi_seat_cv_preserves_batch_results_and_merges_round_moments():
    from cardsharp.fastsim import run_fast_batch, run_fast_cv

    rules, strategy = make_rules(), CountingStrategy(num_decks=6)
    deal_ev = {
        (lo, hi, up): (lo + hi - up - 8) / 32
        for lo in range(1, 11)
        for hi in range(lo, 11)
        for up in range(1, 11)
    }
    options = dict(seed=51, n_players=2)
    rounds = 251_000  # Cross the Rust shard boundary.
    plain = run_fast_batch(rules, strategy, rounds, threads=1, **options)
    earnings = []
    serial = run_fast_cv(
        rules,
        strategy,
        rounds,
        deal_ev_table=deal_ev,
        mu_y=0.0,
        threads=1,
        round_earnings=earnings,
        **options,
    )
    parallel = run_fast_cv(
        rules,
        strategy,
        rounds,
        deal_ev_table=deal_ev,
        mu_y=0.0,
        threads=2,
        **options,
    )
    assert serial.report() == parallel.report()
    assert serial.cv_n == rounds
    assert serial.cv_y_M2 > 0
    assert serial.control_variate_he_with_ci() is not None
    assert {k: v for k, v in serial.report().items() if not k.startswith("cv_")} == {
        k: v for k, v in plain.report().items() if not k.startswith("cv_")
    }
    assert len(earnings) == rounds
    assert sum(earnings) == plain.net_sum


@needs_core
def test_vis_prefers_the_cpu_core_for_supported_rules():
    rules, strategy = make_rules(), BasicStrategy()
    assert resolve_engine(rules, strategy, needs_per_round=True).use_core
    with pytest.raises(RuntimeError, match="per-round output.*requires the CPU core"):
        resolve_engine(rules, strategy, requested="gpu", needs_per_round=True)


@needs_core
def test_csm_and_realistic_shuffles_run_on_the_core():
    assert resolve_engine(make_rules(use_csm=True), BasicStrategy()).use_core
    assert resolve_engine(make_rules(), BasicStrategy(), shuffle_type="riffle").use_core


def test_unknown_shuffle_type_falls_back():
    choice = resolve_engine(make_rules(), BasicStrategy(), shuffle_type="wash")
    assert not choice.use_core
    assert "unknown shuffle_type" in choice.reason


def test_requested_fast_raises_with_blockers():
    class CustomStrategy(BasicStrategy):
        pass

    with pytest.raises(RuntimeError, match="not table-encodable"):
        resolve_engine(make_rules(), CustomStrategy(), requested="fast")


@needs_core
def test_aggressive_strategy_runs_on_rust_cpu():
    rules, strategy = make_rules(), AggressiveStrategy()
    assert strategy_is_encodable(strategy)
    assert resolve_engine(rules, strategy).use_core
    run = simulate(rules, strategy, 10_000, seed=51, engine="fast")
    basic = simulate(rules, BasicStrategy(), 10_000, seed=51, engine="fast")
    assert run.engine == "fast"
    assert run.stats.n_rounds == 10_000
    assert run.stats.report() != basic.stats.report()


@needs_core
def test_analysis_matches_standalone_rust_runs_with_and_without_graph(
    monkeypatch, capsys
):
    import sys
    from types import SimpleNamespace

    from cardsharp.blackjack import blackjack, solver
    from cardsharp.blackjack.strategy import SolverStrategy

    solution = SimpleNamespace(house_edge=0.005, strategy={})
    monkeypatch.setattr(solver, "solve", lambda *_args, **_kwargs: solution)
    calls = []
    plotted = {}

    def capture_run(rules, strategy, rounds, **options):
        run = simulate(rules, strategy, rounds, **options)
        calls.append((rules, type(strategy), run))
        return run

    class Graph:
        def __init__(self, max_games, strategies):
            assert max_games == 200
            assert list(strategies) == [
                "Basic",
                "Counting",
                "Aggressive",
                "Martingale",
                "Solver",
            ]

        def plot_earnings(self, name, earnings):
            plotted[name] = earnings

    monkeypatch.setattr(blackjack, "simulate", capture_run)
    monkeypatch.setattr(blackjack, "MultiStrategyBlackjackGraph", Graph)
    monkeypatch.setattr(blackjack.plt, "ioff", lambda: None)
    monkeypatch.setattr(blackjack.plt, "show", lambda: None)
    args = [
        "blackjack",
        "--analysis",
        "--num_games",
        "200",
        "--seed",
        "51",
        "--num_players",
        "2",
        "--bankroll",
        "180",
        "--shuffle_type",
        "riffle",
        "--shuffle_count",
        "3",
        "--single_cpu",
    ]

    def run_analysis(extra_args):
        monkeypatch.setattr(sys, "argv", args + extra_args)
        blackjack.main()
        return capsys.readouterr().out

    plain_output = run_analysis([])
    assert "Engine: Rust fast core" in plain_output
    assert run_analysis(["--vis"]) == plain_output
    classes = [
        BasicStrategy,
        CountingStrategy,
        AggressiveStrategy,
        MartingaleStrategy,
        SolverStrategy,
    ]
    assert [strategy_type for _, strategy_type, _ in calls] == classes * 2

    for name, (rules, strategy_type, plain), (_, _, visual) in zip(
        plotted, calls[:5], calls[5:], strict=True
    ):
        strategy = (
            SolverStrategy(solution)
            if strategy_type is SolverStrategy
            else strategy_type()
        )
        standalone = simulate(
            rules,
            strategy,
            200,
            seed=51,
            engine="fast",
            n_players=2,
            initial_bankroll=180,
            shuffle_type="riffle",
            shuffle_count=3,
            threads=1,
            needs_per_round=True,
        )
        assert plain.engine == visual.engine == "fast"
        assert (
            plain.stats.report() == visual.stats.report() == standalone.stats.report()
        )
        assert plain.round_earnings is None
        assert plotted[name] == visual.round_earnings == standalone.round_earnings


def test_simulate_python_fallback_produces_stats():
    run = simulate(
        make_rules(), BasicStrategy(), num_rounds=200, seed=7, engine="python"
    )
    assert run.engine == "python"
    assert run.stats.n_rounds == 200
    assert run.stats.games_played == 200
    assert run.stats.bet_sum == 200 * 10


def test_simulate_python_fallback_can_collect_round_earnings():
    rules = make_rules()
    plain = simulate(rules, BasicStrategy(), 20, seed=7, engine="python")
    traced = simulate(
        rules, BasicStrategy(), 20, seed=7, engine="python", needs_per_round=True
    )
    assert traced.stats.report() == plain.stats.report()
    assert plain.round_earnings is None
    assert len(traced.round_earnings) == 20
    assert sum(traced.round_earnings) == traced.stats.net_sum


@needs_core
def test_basic_strategy_resolves_to_fast_core():
    choice = resolve_engine(make_rules(), BasicStrategy(), requested="auto")
    assert choice.use_core


@needs_core
def test_simulate_fast_engine_round_count_and_determinism():
    rules, strategy = make_rules(), BasicStrategy()
    a = simulate(rules, strategy, num_rounds=50_000, seed=11, engine="fast")
    b = simulate(rules, strategy, num_rounds=50_000, seed=11, engine="fast")
    assert a.engine == "fast"
    assert a.stats.n_rounds == 50_000
    assert a.stats.report() == b.stats.report()


@needs_core
def test_round_earnings_preserve_reports_and_order_across_cpu_shards():
    rules = make_rules()
    # The batch spans the 250,000-round shard boundary.
    args = rules, CountingStrategy(num_decks=6), 251_000
    plain = simulate(*args, seed=51, n_players=2, threads=1, engine="fast")
    serial = simulate(*args, seed=51, n_players=2, threads=1, needs_per_round=True)
    parallel = simulate(*args, seed=51, n_players=2, threads=2, needs_per_round=True)

    assert plain.engine == serial.engine == parallel.engine == "fast"
    assert plain.stats.report() == serial.stats.report() == parallel.stats.report()
    assert serial.round_earnings == parallel.round_earnings
    assert len(serial.round_earnings) == 251_000
    assert sum(serial.round_earnings) == plain.stats.net_sum


@needs_core
def test_cli_vis_plots_the_same_seeded_fast_simulation(monkeypatch, capsys):
    import sys

    from cardsharp.blackjack import blackjack

    plotted = []

    class Graph:
        def __init__(self, max_games):
            assert max_games == 100

        def plot_earnings(self, earnings):
            plotted.extend(earnings)

    monkeypatch.setattr(blackjack, "BlackjackGraph", Graph)
    monkeypatch.setattr(blackjack.plt, "show", lambda: None)
    monkeypatch.setattr(blackjack.plt, "ioff", lambda: None)
    args = [
        "blackjack",
        "--simulate",
        "--engine",
        "fast",
        "--num_games",
        "100",
        "--seed",
        "51",
    ]

    def summary(extra_args):
        monkeypatch.setattr(sys, "argv", args + extra_args)
        blackjack.main()
        output = capsys.readouterr().out
        assert "Engine: Rust fast core" in output
        return output.split("Simulation completed.\n")[1].split("\nDuration")[0]

    plain = summary([])
    assert summary(["--vis"]) == plain
    assert len(plotted) == 100
    assert f"Net Earnings: ${sum(plotted):,.2f}" in plain


@needs_core
def test_solver_strategy_with_and_without_ev_table_runs_on_cpu():
    from cardsharp.blackjack.solver import solve
    from cardsharp.blackjack.strategy import SolverStrategy

    rules = make_rules(num_decks=6)
    sol = solve(rules, mode="fast")
    strategy = SolverStrategy(sol)
    assert strategy_is_encodable(strategy)
    run = simulate(rules, strategy, num_rounds=20_000, seed=3, engine="fast")
    assert run.engine == "fast"

    cd_strategy = SolverStrategy(sol, use_ev_table=True)
    assert strategy_is_encodable(cd_strategy)
    cd_run = simulate(rules, cd_strategy, num_rounds=20_000, seed=3, engine="fast")
    assert cd_run.engine == "fast"
    assert cd_run.stats.n_rounds == 20_000
    with pytest.raises(
        RuntimeError, match="composition-dependent strategy requires the CPU core"
    ):
        resolve_engine(rules, cd_strategy, requested="gpu")


@needs_core
def test_woo_benchmark_and_diagnostic_agree_on_composition_play(
    monkeypatch, capsys, mocker
):
    import sys

    from cardsharp.blackjack.blackjack import build_deal_ev_table
    from cardsharp.blackjack.stats import SimulationStats
    from cardsharp.fastsim import attach_cv_from_cells, make_core_rules
    from cardsharp.tools import deal_ev_diagnostic, woo_benchmark

    label = "6dH17"
    config = woo_benchmark.WOO_OPTIMAL[label]
    rules = woo_benchmark.woo_rules(*config[:2])
    solution = woo_benchmark.solve(rules, mode="auto")
    monkeypatch.setattr(woo_benchmark, "solve", lambda rules, mode: solution)
    monkeypatch.setattr(deal_ev_diagnostic, "solve", lambda rules, mode: solution)

    options = dict(num_games=20_000, master_seed=42, threads=1)
    default = woo_benchmark.run_config(label, *config, **options)
    assert "Engine: Rust core (CD strategy with CV)" in capsys.readouterr().out
    assert default["cv"]["half"] < default["raw"][3]

    table = woo_benchmark.run_config(label, *config, engine="fast", **options)
    assert table["cv"] is None
    assert table["raw"] != default["raw"]
    capsys.readouterr()

    monkeypatch.setattr(deal_ev_diagnostic.logging, "disable", lambda level: None)
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "deal_ev_diagnostic",
            "--num_decks",
            "6",
            "--no_das",
            "--num_rounds",
            str(options["num_games"]),
            "--seed",
            str(options["master_seed"]),
            "--threads",
            "2",
        ],
    )
    diagnostic = mocker.spy(deal_ev_diagnostic, "simulate_fast")
    deal_ev_diagnostic.main()
    output = capsys.readouterr().out
    assert "Engine: Rust core (composition-dependent first decisions)" in output
    assert "simulated HE (CV)" in output
    assert output.count("TOTAL") == 2
    diagnostic.assert_called_once_with(mocker.ANY, 20_000, 42, 2, use_ev_table=True)
    assert (
        make_core_rules(diagnostic.call_args.args[0]).digest()
        == make_core_rules(rules).digest()
    )

    # Undo the diagnostic's per-deal subtraction to recover the raw and CV
    # estimates from the same cells used to print the grouped residuals.
    deal_ev = build_deal_ev_table(solution.ev_table, rules)
    cells = [(0, 0.0, 0.0)] * 1_000
    for (lo, hi, up), (n, sum_d, sum_d2) in diagnostic.spy_return.items():
        y = deal_ev[lo, hi, up]
        idx = (lo - 1) * 100 + (hi - 1) * 10 + up - 1
        cells[idx] = n, sum_d + n * y, sum_d2 + 2 * y * sum_d + n * y * y

    stats = attach_cv_from_cells(
        SimulationStats(), cells, deal_ev, -solution.house_edge
    )
    reconstructed = stats.control_variate_he_with_ci()
    assert reconstructed["n"] == options["num_games"]
    assert reconstructed["baseline_he"] == pytest.approx(default["raw"][0], abs=1e-12)
    assert reconstructed["baseline_half"] == pytest.approx(default["raw"][3], abs=1e-12)
    assert reconstructed == pytest.approx(default["cv"], abs=1e-10)


@needs_core
def test_run_fast_per_deal_returns_stats_and_cells():
    """Facade for the per-deal EV diagnostic: stats lift into
    SimulationStats (per_deal key consumed, not leaked) and the cells
    cover every simulated round."""
    from cardsharp.fastsim import run_fast_per_deal

    rules = make_rules(penetration=0.01)  # fresh shoe: the diagnostic's mode
    stats, cells = run_fast_per_deal(rules, BasicStrategy(), 5_000, seed=31)
    assert stats.n_rounds == 5_000
    assert len(cells) == 1000
    assert sum(n for n, _, _ in cells) == 5_000


@needs_core
def test_attach_cv_from_cells_matches_per_round_welford():
    """The CV accumulators derived from per-deal cells must equal what
    per-round Welford accumulation produces on the same rounds (Y is
    constant within a cell, so the reconstruction is exact algebra)."""
    from cardsharp.blackjack.stats import SimulationStats
    from cardsharp.fastsim import attach_cv_from_cells

    # Three synthetic deal cells with hand-picked X samples.
    rounds = {
        (5, 9, 6): [1.0, -1.0, -1.0, 1.0, 1.5],
        (10, 10, 10): [0.0, 1.0, -1.0],
        (1, 10, 2): [1.5, 1.5],
    }
    deal_ev = {(5, 9, 6): -0.05, (10, 10, 10): 0.55, (1, 10, 2): 1.45}
    mu_y = -0.006

    # Reference: the Python engine's per-round accumulation.
    reference = SimulationStats()
    reference.cv_mu_y = mu_y
    for key, xs in rounds.items():
        for x in xs:
            reference.record_round(x * 10.0, 10.0, 10.0, cv_y=deal_ev[key])

    # Cells as the core would report them.
    cells = [(0, 0.0, 0.0)] * 1000
    cells = list(cells)
    for (lo, hi, up), xs in rounds.items():
        idx = (lo - 1) * 100 + (hi - 1) * 10 + (up - 1)
        cells[idx] = (len(xs), sum(xs), sum(x * x for x in xs))

    derived = SimulationStats()
    attach_cv_from_cells(derived, cells, deal_ev, mu_y)

    assert derived.cv_n == reference.cv_n
    for field in ("cv_x_mean", "cv_y_mean", "cv_x_M2", "cv_y_M2", "cv_xy_C"):
        assert getattr(derived, field) == pytest.approx(
            getattr(reference, field), abs=1e-12
        ), field

    ref_est = reference.control_variate_he_with_ci()
    der_est = derived.control_variate_he_with_ci()
    assert der_est["he"] == pytest.approx(ref_est["he"], abs=1e-12)
    assert der_est["half"] == pytest.approx(ref_est["half"], abs=1e-12)


@needs_core
def test_run_fast_cv_against_solver():
    """End-to-end: fresh-shoe CV on the core lands near the solver's
    table EV with a substantially tighter CI than the plain estimator."""
    from cardsharp.blackjack.blackjack import build_deal_ev_table
    from cardsharp.blackjack.solver import solve, strategy_house_edge
    from cardsharp.blackjack.strategy import SolverStrategy
    from cardsharp.fastsim import run_fast_cv

    rules = make_rules(penetration=0.01)  # fresh shoe: the solver's model
    sol = solve(rules, mode="auto")
    deal_ev = build_deal_ev_table(sol.ev_table, rules)
    strategy = SolverStrategy(sol)  # pure table: encodable

    stats = run_fast_cv(
        rules, strategy, 400_000, seed=4242, deal_ev_table=deal_ev, mu_y=-sol.house_edge
    )
    est = stats.control_variate_he_with_ci()
    assert est is not None
    assert stats.cv_n == 400_000

    # The CV estimate converges to the achievable table EV; allow the
    # documented few-bp achievability gap above the CD reference plus
    # 4-sigma noise.
    table_he = strategy_house_edge(sol, rules)
    assert abs(est["he"] - table_he) < 0.0010 + 4 * est["half"], (
        f"CV HE {est['he']:.5f} vs table {table_he:.5f} "
        f"(half-width {est['half']:.5f})"
    )
    # A real variance reduction over the plain estimator. The deal-EV
    # control variate buys ~20% at 6 decks (the 2026-06-09 Python-engine
    # measurement: +/-4.5bp CV vs +/-5.1bp plain at 20M rounds); floor
    # well below that to leave room for estimation noise.
    assert est["reduction_pct"] > 10.0
    assert est["half"] < est["baseline_half"]


@needs_core
def test_fast_cv_matches_python_cv_statistically():
    """Cross-engine: the core's cell-derived CV and the Python engine's
    per-round CV are the same estimator -- estimates agree within joint
    noise and the variance reductions land in the same range."""
    import random as _random

    from cardsharp.blackjack.blackjack import build_deal_ev_table, play_game
    from cardsharp.blackjack.solver import solve
    from cardsharp.blackjack.stats import SimulationStats
    from cardsharp.blackjack.strategy import SolverStrategy
    from cardsharp.common.io_interface import DummyIOInterface
    from cardsharp.common.shoe import Shoe
    from cardsharp.fastsim import run_fast_cv

    rules = make_rules(penetration=0.01)
    sol = solve(rules, mode="auto")
    deal_ev = build_deal_ev_table(sol.ev_table, rules)
    mu_y = -sol.house_edge

    fast = run_fast_cv(
        rules, SolverStrategy(sol), 300_000, seed=77, deal_ev_table=deal_ev, mu_y=mu_y
    )
    fast_est = fast.control_variate_he_with_ci()

    _random.seed(77)
    py_stats = SimulationStats()
    py_stats.cv_mu_y = mu_y
    strategy = SolverStrategy(sol)
    shoe = Shoe(num_decks=rules.num_decks, penetration=rules.penetration)
    io = DummyIOInterface()
    for _ in range(30_000):
        _net, _total, _initial, report, shoe = play_game(
            rules, io, ["P"], strategy, shoe, 1000, ev_table=deal_ev
        )
        py_stats.merge(SimulationStats.from_dict(report))
    py_est = py_stats.control_variate_he_with_ci()

    joint = 1.2 * (fast_est["half"] + py_est["half"])
    assert abs(fast_est["he"] - py_est["he"]) < joint, (
        f"fast {fast_est['he']:.5f}+/-{fast_est['half']:.5f} vs "
        f"python {py_est['he']:.5f}+/-{py_est['half']:.5f}"
    )
    assert abs(fast_est["reduction_pct"] - py_est["reduction_pct"]) < 15.0
