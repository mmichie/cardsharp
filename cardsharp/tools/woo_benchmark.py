#!/usr/bin/env python
"""Benchmark the simulator against the Wizard of Odds calculator.

For each rule set pinned against the WoO blackjack calculator
(tests/blackjack/solver/test_engine.py::TestWoOReference), runs a simulation
with a fresh shoe every round, composition-dependent first decisions and a
solver-EV control variate. It reports the simulated house edge against both
the WoO Optimal value and this package's solver. The default uses the Rust
core when installed. Use --engine python for the reference engine.

Interpretation guide (see beads-8o8/beads-caz and the RESOLVED note in
TestWoOReference): our solver and WoO Optimal agree within ~1 bp at
every config -- both compute the full composition-dependent optimum,
including re-optimized stand-vs-hit at every post-hit card. The
simulator uses a strategy table after the first decision. The June 2026
Python benchmark measured a gap of about +6 bp versus the solver at 1-2
decks and about +1.5 bp in a 6-deck precision run.

With --engine fast this benchmark uses the PURE TABLE strategy
(SolverStrategy without the ev_table) for comparison with prior runs.
The natural reference is then
strategy_house_edge(sol, rules), which prices table FIRST decisions but
embeds optimal composition-dependent continuations (see its docstring
caveat), so sim-table isolates the post-first-decision continuation
achievability gap. Measured at 200M games/config on 2026-06-09:
+6.3/+7.6 bp at 1 deck, +3.9 at 2 decks, +2.9/+4.1 at 6 decks, each
+/-1.6 bp -- consistent with the accuracy chain's continuation-gap
account, and larger than the docstring's "order of magnitude smaller
than the first-decision effect" guess.

Example:
    python -m cardsharp.tools.woo_benchmark --num_games 40000000
    python -m cardsharp.tools.woo_benchmark --num_games 1000000 --configs 1dH17
    python -m cardsharp.tools.woo_benchmark --engine fast --num_games 200000000
"""

import argparse
import multiprocessing
import os
import random
import time

from cardsharp.blackjack.blackjack import build_deal_ev_table, play_game_batch
from cardsharp.blackjack.rules import Rules
from cardsharp.blackjack.solver import solve, strategy_house_edge
from cardsharp.blackjack.stats import SimulationStats
from cardsharp.blackjack.strategy import SolverStrategy
from cardsharp.common.io_interface import DummyIOInterface
from cardsharp.fastsim import CORE_AVAILABLE, run_fast_batch, run_fast_cv

# WoO calculator "Optimal results" (perfect composition-dependent
# strategy + reshuffle every hand), pulled via Playwright on 2026-05-12.
# Rule set: no-DAS, double-any, resplit-to-2-hands, no resplit-aces,
# no hit-split-aces, OBO/peek, late surrender, blackjack 3:2.
# Keep in sync with tests/blackjack/solver/test_engine.py.
WOO_OPTIMAL = {
    "1dH17": (1, True, 0.0013076),
    "1dS17": (1, False, -0.0004632),
    "2dH17": (2, True, 0.0048575),
    "6dH17": (6, True, 0.0070486),
    "6dS17": (6, False, 0.0050619),
}


def woo_rules(num_decks, h17):
    return Rules(
        num_decks=num_decks,
        dealer_hit_soft_17=h17,
        allow_double_down=True,
        allow_split=True,
        allow_double_after_split=False,
        allow_resplitting=False,
        allow_surrender=True,
        allow_late_surrender=True,
        dealer_peek=True,
        blackjack_payout=1.5,
        penetration=0.01,  # fresh shoe every round: WoO's reshuffle model
        min_bet=10,
        max_bet=1000,
    )


def run_config(
    label, num_decks, h17, woo_he, num_games, master_seed, engine="auto", threads=0
):
    rules = woo_rules(num_decks, h17)

    t0 = time.time()
    print(f"\n[{label}] solving (mode=auto)...", flush=True)
    sol = solve(rules, mode="auto")
    table_he = strategy_house_edge(sol, rules)
    print(
        f"[{label}] solver HE = {sol.house_edge * 100:+.4f}%  "
        f"table HE = {table_he * 100:+.4f}%  "
        f"(WoO Optimal {woo_he * 100:+.4f}%)  solve took {time.time() - t0:.0f}s",
        flush=True,
    )

    if engine == "fast":
        return run_config_fast(
            label, rules, sol, table_he, woo_he, num_games, master_seed, threads
        )

    strategy = SolverStrategy(sol, use_ev_table=True)
    deal_ev_table = build_deal_ev_table(sol.ev_table, rules)
    mu_y = -sol.house_edge

    t0 = time.time()
    if engine == "auto" and CORE_AVAILABLE:
        print(f"[{label}] Engine: Rust core (CD strategy with CV)", flush=True)
        agg = run_fast_cv(
            rules,
            strategy,
            num_games,
            master_seed,
            deal_ev_table,
            mu_y,
            threads=threads,
        )
    else:
        print(f"[{label}] Engine: Python reference (CD strategy with CV)", flush=True)
        agg = _run_reference_cv(
            rules, strategy, num_games, master_seed, deal_ev_table, mu_y
        )
    elapsed = time.time() - t0
    print(
        f"[{label}] {num_games:,} games in {elapsed:.0f}s "
        f"({num_games / elapsed:,.0f} games/s)",
        flush=True,
    )

    he_raw = agg.house_edge_with_ci(0.95)
    if he_raw is None:
        raise RuntimeError(f"[{label}] no rounds recorded")
    cv = agg.control_variate_he_with_ci(0.95)
    he, _, _, half = he_raw
    print(
        f"[{label}] sim HE = {he * 100:+.4f}% +/- {half * 100:.4f}% (raw)", flush=True
    )
    if cv:
        print(
            f"[{label}] sim HE = {cv['he'] * 100:+.4f}% +/- {cv['half'] * 100:.4f}% (CV)",
            flush=True,
        )
    return {
        "label": label,
        "woo": woo_he,
        "solver": sol.house_edge,
        "raw": he_raw,
        "cv": cv,
    }


def _run_reference_cv(rules, strategy, num_games, master_seed, deal_ev_table, mu_y):
    random.seed(master_seed)
    cpu_count = multiprocessing.cpu_count()
    games_per_cpu, remainder = divmod(num_games, cpu_count)
    batches = [games_per_cpu + (1 if i < remainder else 0) for i in range(cpu_count)]
    worker_seeds = [random.randint(0, 2**63 - 1) for _ in range(cpu_count)]

    with multiprocessing.Pool() as pool:
        batch_args = [
            (
                rules,
                DummyIOInterface(),
                ["Player"],
                batch,
                strategy,
                1000,
                "perfect",
                None,
                worker_seeds[i],
                deal_ev_table,
            )
            for i, batch in enumerate(batches)
        ]
        results = pool.starmap(play_game_batch, batch_args)

    agg = SimulationStats()
    agg.cv_mu_y = mu_y
    for batch_dict, _, _ in results:
        agg.merge(SimulationStats.from_dict(batch_dict))
    return agg


def run_config_fast(
    label, rules, sol, table_he, woo_he, num_games, master_seed, threads=0
):
    """Fast-core leg: table-only strategy, no CV, Rayon-sharded.

    table_he (strategy_house_edge) prices the table's first decisions with
    optimal continuations, so sim-table isolates the post-first-decision
    continuation achievability gap (positive, shrinking with deck count)
    rather than converging to zero.
    """
    strategy = SolverStrategy(sol)  # table-only: encodable for the core

    t0 = time.time()
    agg = run_fast_batch(rules, strategy, num_games, master_seed, threads=threads)
    elapsed = time.time() - t0
    threads_desc = f"{threads} threads" if threads else "all cores"
    print(
        f"[{label}] {num_games:,} games in {elapsed:.0f}s "
        f"({num_games / elapsed:,.0f} games/s, {threads_desc})",
        flush=True,
    )

    he_raw = agg.house_edge_with_ci(0.95)
    if he_raw is None:
        raise RuntimeError(f"[{label}] no rounds recorded")
    he, _, _, half = he_raw
    print(
        f"[{label}] sim HE = {he * 100:+.4f}% +/- {half * 100:.4f}%  "
        f"(table target {table_he * 100:+.4f}%, "
        f"gap {(he - table_he) * 1e4:+.2f} bp)",
        flush=True,
    )
    return {
        "label": label,
        "woo": woo_he,
        "solver": sol.house_edge,
        "table": table_he,
        "raw": he_raw,
        "cv": None,
    }


def print_report(rows, num_games, engine="auto"):
    bp = 1e4
    fast = engine == "fast"
    strat_desc = "table strategy (Rust core)" if fast else "CD strategy"
    print("\n" + "=" * 96)
    print(
        f"Simulator vs Wizard of Odds Optimal -- fresh shoe per round, "
        f"{strat_desc}, {num_games:,} games per config"
    )
    print(
        "Rules: no-DAS, double any 2, split to 2 hands, no RSA/HSA, peek, "
        "late surrender, 3:2"
    )
    print("=" * 96)
    header = (
        f"{'config':<7} {'WoO':>8} {'solver':>8} {'table':>8} "
        f"{'sim':>9} {'+/-':>6} {'sim-table':>9} {'sim-WoO':>8} {'sim-solver':>10}"
        if fast
        else f"{'config':<7} {'WoO':>8} {'solver':>8} {'sim (CV)':>9} "
        f"{'+/-':>6} {'sim-WoO':>8} {'sim-solver':>10}"
    )
    print(header + "   (all in bp of initial bet)")
    print("-" * 96)
    for r in rows:
        est = r["cv"] if r["cv"] else None
        if est:
            he, half = est["he"], est["half"]
        else:
            he, _, _, half = r["raw"]
        if fast:
            print(
                f"{r['label']:<7} {r['woo'] * bp:>8.2f} {r['solver'] * bp:>8.2f} "
                f"{r['table'] * bp:>8.2f} {he * bp:>9.2f} {half * bp:>6.2f} "
                f"{(he - r['table']) * bp:>+9.2f} {(he - r['woo']) * bp:>+8.2f} "
                f"{(he - r['solver']) * bp:>+10.2f}"
            )
        else:
            print(
                f"{r['label']:<7} {r['woo'] * bp:>8.2f} {r['solver'] * bp:>8.2f} "
                f"{he * bp:>9.2f} {half * bp:>6.2f} "
                f"{(he - r['woo']) * bp:>+8.2f} {(he - r['solver']) * bp:>+10.2f}"
            )
    print("-" * 96)
    if fast:
        print(
            "Expected: sim-table isolates the post-first-decision "
            "continuation achievability gap\n(strategy_house_edge embeds "
            "optimal continuations): ~+6-8 bp at 1 deck, ~+3-4 bp at\n2-6 "
            "decks (200M games/config, 2026-06-09). sim-WoO / sim-solver "
            "add the first-decision\nTD-vs-CD effect on top and match the "
            "documented achievability bands."
        )
    else:
        print(
            "Historical Python runs (2026-06-09) measured a sim-solver gap of about "
            "+6 bp at 1-2 decks\nand +1.5 bp in a 6-deck H17 precision run. The "
            "simulator uses a strategy table\nafter the first decision while the "
            "solver re-optimizes play as cards are drawn."
        )


def main():
    parser = argparse.ArgumentParser(
        description="Large-sample simulator benchmark vs WoO calculator values."
    )
    parser.add_argument(
        "--num_games",
        type=int,
        default=40_000_000,
        help="games per configuration (default 40M: CV CI ~ +/-3bp)",
    )
    parser.add_argument(
        "--configs",
        nargs="*",
        default=list(WOO_OPTIMAL),
        choices=list(WOO_OPTIMAL),
        help="subset of configs to run",
    )
    parser.add_argument("--seed", type=int, default=20260609)
    parser.add_argument(
        "--engine",
        choices=["auto", "python", "fast"],
        default="auto",
        help="auto (default) uses CD strategy and CV on Rust when installed, "
        "with a Python fallback. python selects the reference engine with CD and CV. "
        "fast runs the fixed-table Rust benchmark against strategy_house_edge.",
    )
    parser.add_argument(
        "--threads",
        type=int,
        default=0,
        help="Rust worker threads (0 = all cores). Results are "
        "bit-identical for a given seed regardless of thread count.",
    )
    args = parser.parse_args()

    os.environ["BLACKJACK_DISABLE_LOGGING"] = "1"

    rows = []
    for i, label in enumerate(args.configs):
        num_decks, h17, woo_he = WOO_OPTIMAL[label]
        rows.append(
            run_config(
                label,
                num_decks,
                h17,
                woo_he,
                args.num_games,
                args.seed + i,
                engine=args.engine,
                threads=args.threads,
            )
        )
    print_report(rows, args.num_games, engine=args.engine)


if __name__ == "__main__":
    main()
