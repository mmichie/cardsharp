"""Card-stream parity suite: Rust core vs Python reference engine (beads-9ro.5).

Both engines play identical injected card sequences; every comparable
quantity must match exactly: money flow (net, initial, total bets),
per-hand outcomes, and cards consumed. Where stream injection cannot reach
-- shuffle timing across rounds and mid-round shoe exhaustion -- the suite
compares shuffle epochs instead, which depend only on consumption counts
and are therefore RNG-independent.

This is the accuracy gate from docs/optimization_principles.md: same
inputs, identical outcomes, edge cases thoroughly.
"""

import logging
import os
import random
from types import SimpleNamespace

import pytest

cardsharp_core = pytest.importorskip(
    "cardsharp_core",
    reason="cardsharp-core extension not built (uv sync --extra fast)",
)

os.environ["BLACKJACK_DISABLE_LOGGING"] = "1"

from cardsharp.blackjack.blackjack import play_game  # noqa: E402
from cardsharp.blackjack.action import Action  # noqa: E402
from cardsharp.blackjack.decision_logger import decision_logger  # noqa: E402
from cardsharp.blackjack.rules import Rules  # noqa: E402
from cardsharp.blackjack.strategy import (  # noqa: E402
    AggressiveStrategy,
    BasicStrategy,
    CountingStrategy,
    MartingaleStrategy,
    SolverStrategy,
)
from cardsharp.common.card import Card, Rank, Suit  # noqa: E402
from cardsharp.common.io_interface import DummyIOInterface  # noqa: E402
from cardsharp.common.shoe import Shoe  # noqa: E402
from cardsharp.fastsim import (  # noqa: E402
    encode_composition_table,
    encode_counting_config,
    encode_strategy_table,
    make_core_rules,
)

decision_logger.set_level(logging.ERROR)


def make_rules(**overrides):
    kwargs = dict(
        num_decks=6,
        dealer_peek=True,
        allow_double_after_split=True,
        allow_split=True,
        allow_insurance=True,
        allow_surrender=True,
        min_bet=10,
        max_bet=1000,
        penetration=0.75,
        dealer_hit_soft_17=True,
        max_splits=3,
    )
    kwargs.update(overrides)
    return Rules(**kwargs)


class AlwaysInsureStrategy(BasicStrategy):
    def decide_insurance(self, player) -> bool:
        return True


class StreamExhausted(IndexError):
    """The fixed stream cannot supply another card."""


class FixedStreamShoe(Shoe):
    def _reshuffle_discards_mid_round(self):
        raise StreamExhausted


def python_stream(rules, strategy, codes, n_players=1, bankroll=1000):
    """Play rounds from a fixed card sequence through the Python engine."""
    player_names = [f"P{i}" for i in range(n_players)]
    shoe = FixedStreamShoe(num_decks=rules.num_decks, penetration=1.0)
    shoe.cards = [Card(Suit.SPADES, Rank(c)) for c in codes]
    shoe.next_card_index = 0
    shoe.total_cards = len(shoe.cards)
    shoe.reshuffle_point = len(shoe.cards) + 10_000  # never shuffle
    rounds = []
    while shoe.total_cards - shoe.next_card_index >= 4 * (n_players + 1):
        before = shoe.next_card_index
        try:
            net, total, initial, report, shoe = play_game(
                rules, DummyIOInterface(), player_names, strategy, shoe, bankroll
            )
        except StreamExhausted:
            break  # exhausted mid-round
        rounds.append(
            {
                "net": net,
                "total": total,
                "initial": initial,
                "wins": report["player_wins"],
                "losses": report["dealer_wins"],
                "draws": report["draws"],
                "consumed": shoe.next_card_index - before,
            }
        )
    return rounds


def rust_stream(
    rules, strategy, codes, n_players=1, bankroll=1000, always_insure=False
):
    table = encode_strategy_table(strategy, rules)
    counting = (
        encode_counting_config(strategy) if type(strategy) is CountingStrategy else None
    )
    records = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        table,
        bytes(codes),
        n_players=n_players,
        initial_bankroll=bankroll,
        always_insure=always_insure,
        counting=counting,
        composition_table=encode_composition_table(strategy),
    )
    rounds = []
    for r in records:
        winners = [w for p in r.players for w in p.winners]
        rounds.append(
            {
                "net": sum(p.net for p in r.players),
                "total": sum(p.total_bet for p in r.players),
                "initial": sum(p.initial_bet for p in r.players),
                "wins": winners.count("player"),
                "losses": winners.count("dealer"),
                "draws": winners.count("draw"),
                "consumed": r.cards_consumed,
            }
        )
    return rounds


def assert_streams_match(
    rules, strategy, codes, n_players=1, bankroll=1000, always_insure=False, context=""
):
    try:
        py = python_stream(rules, strategy, codes, n_players, bankroll)
        rs = rust_stream(rules, strategy, codes, n_players, bankroll, always_insure)
        # Python conservatively stops starting rounds near the end of the shoe.
        # Rust may finish additional rounds with the cards that remain.
        for i, expected in enumerate(py):
            actual = rs[i] if i < len(rs) else None
            assert (
                expected == actual
            ), f"round {i} diverged:\n  python={expected}\n  rust=  {actual}"
    except Exception as exc:
        exc.add_note(f"{context}\n  codes={codes}")
        raise
    return len(py)


def weighted_codes(rng, n, weights):
    return rng.choices(range(1, 14), weights=weights, k=n)


def fuzz_rng(seed, trials):
    master_seed = os.environ.get("CARDSHARP_PARITY_SEED")
    if master_seed is None:
        return random.Random(seed), trials, f"seed={seed}"
    return (
        random.Random(f"{int(master_seed)}:{seed}"),
        trials * 20,
        f"CARDSHARP_PARITY_SEED={master_seed}, case seed={seed}",
    )


# Rank weights designed to hammer rare paths: aces and eights force
# splits, resplits, split aces, and surrender fallbacks; tens force
# dealer-blackjack peeks and 16-vs-ten surrenders.
SPLIT_HEAVY = [6, 1, 1, 1, 1, 1, 1, 6, 1, 2, 2, 2, 2]
TEN_HEAVY = [3, 1, 1, 1, 1, 2, 2, 2, 1, 4, 4, 4, 4]
UNIFORM = [1] * 13


FUZZ_CONFIGS = [
    pytest.param({}, UNIFORM, False, 1, 1000, 200, 101, id="base-uniform"),
    pytest.param({}, SPLIT_HEAVY, False, 1, 1000, 250, 102, id="base-splits"),
    pytest.param({}, TEN_HEAVY, False, 1, 1000, 200, 103, id="base-tens"),
    pytest.param(
        {"allow_resplitting": True, "resplit_aces": True, "hit_split_aces": True},
        SPLIT_HEAVY,
        False,
        1,
        1000,
        250,
        104,
        id="resplit-aces-hit",
    ),
    pytest.param(
        {"dealer_hit_soft_17": False, "allow_resplitting": True},
        SPLIT_HEAVY,
        False,
        1,
        1000,
        200,
        105,
        id="s17-resplit",
    ),
    pytest.param(
        {"allow_double_after_split": False, "double_on": "9-11"},
        SPLIT_HEAVY,
        False,
        1,
        1000,
        150,
        106,
        id="no-das-double-9-11",
    ),
    pytest.param(
        {"double_on": "10-11", "allow_surrender": False},
        UNIFORM,
        False,
        1,
        1000,
        150,
        107,
        id="double-10-11-no-surrender",
    ),
    pytest.param(
        {"dealer_peek": False},
        TEN_HEAVY,
        False,
        1,
        1000,
        200,
        108,
        id="no-peek-tens",
    ),
    pytest.param(
        {"dealer_peek": False, "allow_obo": False},
        TEN_HEAVY,
        False,
        1,
        1000,
        150,
        109,
        id="no-peek-no-obo",
    ),
    pytest.param(
        {"dealer_peek": False, "insurance_payout": 3.0},
        TEN_HEAVY,
        True,
        1,
        1000,
        150,
        110,
        id="no-peek-insured",
    ),
    pytest.param(
        {"allow_early_surrender": True},
        TEN_HEAVY,
        False,
        1,
        1000,
        150,
        111,
        id="early-surrender-peek",
    ),
    pytest.param(
        {"allow_early_surrender": True, "dealer_peek": False},
        TEN_HEAVY,
        False,
        1,
        1000,
        150,
        112,
        id="early-surrender-no-peek",
    ),
    pytest.param(
        {"five_card_charlie": True},
        UNIFORM,
        False,
        1,
        1000,
        150,
        113,
        id="charlie",
    ),
    pytest.param(
        {"max_splits": 1}, SPLIT_HEAVY, False, 1, 1000, 150, 114, id="max-splits-1"
    ),
    # The three ENGINE_INERT claims from the rules-surface tripwire
    # (tests/test_fastsim_runner.py): each flag is honored by neither
    # engine on classic strategy-driven rounds. If the Python engine ever
    # starts reading one of these, parity breaks here.
    pytest.param(
        {"allow_late_surrender": True, "allow_surrender": False},
        TEN_HEAVY,
        False,
        1,
        1000,
        100,
        120,
        id="late-surrender-flag-inert",
    ),
    pytest.param(
        {"time_limit": 30}, UNIFORM, False, 1, 1000, 100, 121, id="time-limit-inert"
    ),
    pytest.param(
        {"bonus_payouts": {"suited-6-7-8": 2.0, "7-7-7": 3.0, "five-card-21": 1.5}},
        UNIFORM,
        False,
        1,
        1000,
        100,
        122,
        id="bonus-payouts-inert",
    ),
    pytest.param({"num_decks": 1}, UNIFORM, False, 1, 1000, 150, 115, id="one-deck"),
    pytest.param({"num_decks": 1}, None, False, 1, 1000, 150, 123, id="shuffled-deck"),
    pytest.param({}, SPLIT_HEAVY, False, 1, 15, 200, 116, id="broke-player"),
    pytest.param({}, SPLIT_HEAVY, False, 1, 25, 150, 117, id="one-double-only"),
    pytest.param({}, UNIFORM, False, 3, 1000, 150, 118, id="three-players"),
    pytest.param(
        {"allow_resplitting": True},
        SPLIT_HEAVY,
        False,
        2,
        1000,
        150,
        119,
        id="two-players-resplit",
    ),
]


@pytest.mark.parametrize(
    "overrides,weights,always_insure,n_players,bankroll,trials,seed", FUZZ_CONFIGS
)
def test_stream_parity_fuzz(
    overrides, weights, always_insure, n_players, bankroll, trials, seed
):
    rules = make_rules(**overrides)
    strategy = AlwaysInsureStrategy() if always_insure else BasicStrategy()
    rng, trials, seed_context = fuzz_rng(seed, trials)
    cards_per_trial = 40 + 30 * n_players
    compared = 0
    for trial in range(trials):
        if weights is None:
            codes = list(range(1, 14)) * 4
            rng.shuffle(codes)
        else:
            codes = weighted_codes(rng, cards_per_trial, weights)
        compared += assert_streams_match(
            rules,
            strategy,
            codes,
            n_players,
            bankroll,
            always_insure,
            context=f"{seed_context}, trial {trial}, overrides={overrides}, "
            f"players={n_players}, bankroll={bankroll}, always_insure={always_insure}",
        )
    assert compared >= trials, seed_context  # several rounds per trial expected


# Drives the running count strongly positive: bet ramp, stand/double
# deviations, and TC>=3 insurance all fire. Aces stay frequent so
# insurance offers actually occur.
LOW_HEAVY = [3, 4, 4, 4, 4, 4, 1, 1, 1, 1, 1, 1, 1]


@pytest.mark.parametrize(
    "overrides,weights,trials,seed",
    [
        pytest.param({}, UNIFORM, 150, 201, id="count-uniform"),
        pytest.param({}, LOW_HEAVY, 200, 202, id="count-high-tc"),
        pytest.param({}, TEN_HEAVY, 150, 203, id="count-negative-tc"),
        pytest.param(
            {"dealer_hit_soft_17": False}, LOW_HEAVY, 150, 204, id="count-s17"
        ),
        pytest.param({"dealer_peek": False}, LOW_HEAVY, 150, 205, id="count-no-peek"),
        pytest.param(
            {"allow_resplitting": True}, SPLIT_HEAVY, 150, 206, id="count-resplit"
        ),
    ],
)
def test_counting_stream_parity_fuzz(overrides, weights, trials, seed):
    """Counting parity: the Hi-Lo count, bet ramp, Illustrious 18
    deviations, and TC-based insurance must move money identically in
    both engines. Streams are long so the count evolves across rounds;
    the strategy is fresh per trial (its count is stateful)."""
    rules = make_rules(**overrides)
    rng, trials, seed_context = fuzz_rng(seed, trials)
    compared = 0
    for trial in range(trials):
        codes = weighted_codes(rng, 120, weights)
        strategy = CountingStrategy(num_decks=rules.num_decks)
        compared += assert_streams_match(
            rules,
            strategy,
            codes,
            context=f"{seed_context}, counting trial {trial}, overrides={overrides}",
        )
    assert compared > trials * 3, seed_context  # several rounds per long stream


def test_counting_bet_ramp_rises_with_the_count():
    """A run of low cards must raise later bets identically in both
    engines, and the ramp must actually fire."""
    rules = make_rules()
    codes = [2, 3, 4, 5, 6] * 4 + [10, 10, 10, 10, 10, 10]
    strategy = CountingStrategy(num_decks=rules.num_decks)
    assert_streams_match(rules, strategy, codes, context="bet-ramp")
    rs = rust_stream(rules, CountingStrategy(num_decks=rules.num_decks), codes)
    assert rs, "stream produced no rounds"
    assert any(
        r["initial"] > 10 for r in rs[1:]
    ), f"bet ramp never fired: {[r['initial'] for r in rs]}"


def test_resplit_eights_to_four_hands():
    """8,8 resplit chain reaching the max-hands cap, engine vs engine."""
    rules = make_rules(allow_resplitting=True)
    strategy = BasicStrategy()
    # P 8,8 vs dealer 6; each split hand draws another 8, resplitting to
    # the 4-hand cap, then each hand fills out.
    codes = [8, 6, 8, 10, 8, 8, 10, 9, 3, 7, 5, 10, 10, 10, 10, 10]
    assert_streams_match(rules, strategy, codes, context="resplit-chain")
    records = cardsharp_core.play_card_stream(
        make_core_rules(rules), encode_strategy_table(strategy, rules), bytes(codes)
    )
    assert len(records[0].players[0].hands) == 4
    assert records[0].players[0].actions[0][0] == "split"


def test_eights_versus_ace_surrender_chain():
    """8,8 vs A is chart-Surrender in H17; with surrender disabled the
    fallback chain must split instead. Both paths engine vs engine."""
    strategy = BasicStrategy()
    codes = [8, 1, 8, 9, 10, 10, 10, 5, 9]

    with_surrender = make_rules()
    assert_streams_match(with_surrender, strategy, codes, context="8-8-vs-A-surrender")
    rec = cardsharp_core.play_card_stream(
        make_core_rules(with_surrender),
        encode_strategy_table(strategy, with_surrender),
        bytes(codes),
    )
    assert rec[0].players[0].actions == [["surrender"]]

    no_surrender = make_rules(allow_surrender=False)
    assert_streams_match(no_surrender, strategy, codes, context="8-8-vs-A-split")
    rec = cardsharp_core.play_card_stream(
        make_core_rules(no_surrender),
        encode_strategy_table(strategy, no_surrender),
        bytes(codes),
    )
    assert rec[0].players[0].actions[0][0] == "split"


@pytest.mark.parametrize(
    "pair,upcard", [(2, 2), (2, 3), (3, 2), (3, 3), (4, 5), (4, 6), (6, 2)]
)
def test_basic_strategy_pairs_with_double_after_split(pair, upcard):
    strategy = BasicStrategy()
    codes = [pair, upcard, pair, 10] + [10] * 8
    for das, expected in [(False, "hit"), (True, "split"), (False, "hit")]:
        rules = make_rules(dealer_hit_soft_17=False, allow_double_after_split=das)
        assert assert_streams_match(rules, strategy, codes, context=expected) >= 1
        records = cardsharp_core.play_card_stream(
            make_core_rules(rules), encode_strategy_table(strategy, rules), bytes(codes)
        )
        assert records[0].players[0].actions[0][0] == expected


def test_basic_strategy_soft_19_versus_six_depends_on_soft_17_rule():
    strategy = BasicStrategy()
    codes = [1, 6, 8, 10, 2, 10, 10, 10]
    for h17, expected in [(True, "double"), (False, "stand"), (True, "double")]:
        rules = make_rules(dealer_hit_soft_17=h17)
        assert assert_streams_match(rules, strategy, codes, context=expected) == 1
        records = cardsharp_core.play_card_stream(
            make_core_rules(rules), encode_strategy_table(strategy, rules), bytes(codes)
        )
        assert records[0].players[0].actions[0][0] == expected


@pytest.mark.parametrize(
    "cards, actions, net, consumed",
    [
        pytest.param(
            [12, 4, 2, 10, 6, 10, 10, 10], [["hit", "stand"]], 10.0, 6, id="queen-two"
        ),
        pytest.param(
            [8, 4, 4, 10, 6, 10, 10, 10], [["stand"]], -10.0, 5, id="eight-four"
        ),
        pytest.param(
            [9, 4, 3, 10, 6, 10, 10, 10], [["stand"]], -10.0, 5, id="missing-cell"
        ),
        pytest.param(
            [8, 6, 8, 10, 2, 10, 10, 10],
            [["split", "hit", "stand"], ["stand"]],
            20.0,
            8,
            id="split-hands",
        ),
        pytest.param(
            [1, 6, 7, 10, 10, 10, 10, 10], [["stand"]], 10.0, 5, id="double-or-stand"
        ),
    ],
)
def test_solver_composition_parity(cards, actions, net, consumed, monkeypatch):
    rules = make_rules(allow_surrender=False, allow_double_down=False)
    source = SimpleNamespace(
        strategy={
            **{f"Hard{total}": ["S"] * 10 for total in (12, 18, 20)},
            "Hard10": ["H"] * 10,
        },
        ev_table={
            (2, 10, 4): SimpleNamespace(best_action=Action.HIT),
            (4, 8, 4): SimpleNamespace(best_action=Action.STAND),
            (8, 8, 6): SimpleNamespace(best_action=Action.SPLIT),
            (2, 8, 6): SimpleNamespace(best_action=Action.STAND),
            (1, 7, 6): SimpleNamespace(best_action=Action.DOUBLE, stand=1.0, hit=0.0),
        },
    )
    strategy = SolverStrategy(source, use_ev_table=True)
    decide = strategy.decide_action
    python_actions = []

    def trace_decision(player, dealer_upcard, game):
        action = decide(player, dealer_upcard, game)
        python_actions.append(action.value)
        return action

    monkeypatch.setattr(strategy, "decide_action", trace_decision)
    assert (
        assert_streams_match(rules, strategy, cards, context="solver composition") == 1
    )
    [record] = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        encode_strategy_table(strategy, rules),
        bytes(cards),
        composition_table=encode_composition_table(strategy),
    )
    assert record.players[0].actions == actions
    assert python_actions == [action for hand in actions for action in hand]
    assert record.players[0].net == net
    assert record.cards_consumed == consumed


def test_martingale_progresses_independent_seats_after_settlement(monkeypatch):
    # Seat 0 doubles and loses, loses again, pushes, then wins.
    # Seat 1 wins, loses, wins, then loses.
    cards = [
        5,
        10,
        10,
        6,
        9,
        8,
        6,
        10,
        10,
        10,
        7,
        7,
        8,
        10,
        10,
        10,
        8,
        9,
        8,
        10,
        10,
        10,
        9,
        7,
        8,
        10,
        10,
        10,
        7,
        8,
        8,
    ]
    rules = make_rules(allow_surrender=False)
    strategy = MartingaleStrategy()
    outcomes = []
    settle = strategy.record_outcome

    def record_outcome(net, opening_bet, *, seat):
        outcomes.append((seat, opening_bet, net))
        settle(net, opening_bet, seat=seat)

    monkeypatch.setattr(strategy, "record_outcome", record_outcome)
    python_rounds = python_stream(rules, strategy, cards + [10] * 6, n_players=2)
    rust_rounds = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        encode_strategy_table(strategy, rules),
        bytes(cards),
        n_players=2,
        martingale=(10, None),
    )
    assert len(python_rounds) == len(rust_rounds) == 5
    assert [
        [player.initial_bet for player in record.players] for record in rust_rounds
    ] == [
        [10, 10],
        [20, 10],
        [40, 20],
        [40, 10],
        [10, 20],
    ]
    assert rust_rounds[0].players[0].actions == [["double"]]
    assert rust_rounds[0].players[0].net == -20
    assert outcomes == [
        (seat, player.initial_bet, player.net)
        for record in rust_rounds
        for seat, player in enumerate(record.players)
    ]
    assert [record.cards_consumed for record in rust_rounds] == [
        record["consumed"] for record in python_rounds
    ]


@pytest.mark.parametrize(
    "bankroll,actions,net,consumed",
    [
        pytest.param(20, ["double"], -20, 5, id="funded"),
        pytest.param(10, ["hit", "hit"], -10, 6, id="unaffordable"),
    ],
)
def test_table_maximum_caps_opening_wager(bankroll, actions, net, consumed):
    rules = make_rules(num_decks=1, max_bet=10, allow_surrender=False)
    cards = [5, 10, 6, 8, 2, 10, 10, 10]
    strategy = BasicStrategy()
    assert assert_streams_match(rules, strategy, cards, bankroll=bankroll) == 1
    [record] = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        encode_strategy_table(strategy, rules),
        bytes(cards),
        initial_bankroll=bankroll,
    )
    assert record.players[0].actions == [actions]
    assert record.players[0].initial_bet == 10
    assert record.players[0].net == net
    assert record.cards_consumed == consumed


@pytest.mark.parametrize(
    "cards,bankroll,allow_split,actions,net",
    [
        pytest.param(
            [5, 6, 6, 10, 2, 10, 10, 10], 20, True, ["double"], 20, id="funded-double"
        ),
        pytest.param(
            [5, 6, 6, 10, 2, 10, 10, 10],
            10,
            True,
            ["hit", "stand"],
            10,
            id="unfunded-double",
        ),
        pytest.param(
            [1, 6, 1, 10, 8, 10, 10, 10],
            100,
            False,
            ["hit", "stand"],
            10,
            id="blocked-ace-split",
        ),
        pytest.param(
            [1, 6, 7, 10, 10, 10, 10, 10],
            10,
            True,
            ["stand"],
            10,
            id="unfunded-soft-double",
        ),
    ],
)
def test_aggressive_strategy_uses_legal_fallbacks(
    cards, bankroll, allow_split, actions, net
):
    rules = make_rules(allow_split=allow_split)
    strategy = AggressiveStrategy()
    assert assert_streams_match(rules, strategy, cards, bankroll=bankroll) == 1
    [record] = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        encode_strategy_table(strategy, rules),
        bytes(cards),
        initial_bankroll=bankroll,
    )
    assert record.players[0].actions == [actions]
    assert record.players[0].net == net
    assert record.cards_consumed == (5 if actions == ["stand"] else 6)


def test_martingale_can_double_at_the_opening_table_maximum():
    cards = [10, 10, 7, 8, 10, 10, 7, 8, 5, 10, 6, 8, 9]
    rules = make_rules(max_bet=30, allow_surrender=False)
    strategy = MartingaleStrategy(max_bet_override=100)
    python_rounds = python_stream(rules, strategy, cards + [10] * 3)
    rust_rounds = cardsharp_core.play_card_stream(
        make_core_rules(rules),
        encode_strategy_table(strategy, rules),
        bytes(cards),
        martingale=(10, 100),
    )
    assert [r["initial"] for r in python_rounds] == [10, 20, 30]
    assert [r.players[0].initial_bet for r in rust_rounds] == [10, 20, 30]
    assert rust_rounds[-1].players[0].actions == [["double"]]
    assert rust_rounds[-1].players[0].net == python_rounds[-1]["net"] == 60


@pytest.mark.parametrize("resplit_aces,expected_hands", [(False, 2), (True, 3)])
def test_split_aces_can_resplit_only_when_allowed(resplit_aces, expected_hands):
    rules = make_rules(allow_resplitting=True, resplit_aces=resplit_aces)
    strategy = BasicStrategy()
    # P A,A vs dealer 9; the split hands draw an ace and a ten.
    codes = [1, 9, 1, 8, 1, 10, 10, 10]
    assert assert_streams_match(rules, strategy, codes, context="split-aces") == 1
    rec = cardsharp_core.play_card_stream(
        make_core_rules(rules), encode_strategy_table(strategy, rules), bytes(codes)
    )
    player = rec[0].players[0]
    assert len(player.hands) == expected_hands
    assert all(len(h) == 2 for h in player.hands)


def test_five_card_charlie_wins_against_dealer_twenty():
    rules = make_rules(five_card_charlie=True)
    codes = [2, 10, 2, 10, 2, 2, 2, 9]
    assert assert_streams_match(rules, BasicStrategy(), codes, context="charlie") == 1
    assert rust_stream(rules, BasicStrategy(), codes)[0]["net"] == 10.0


def test_dealer_soft_17_draw_chain_differs_by_rule():
    """Dealer A,6 must draw under H17 and stand under S17."""
    strategy = BasicStrategy()
    # P 10,10 stands; dealer A,6.
    codes = [10, 1, 10, 6, 4, 9]
    h17 = make_rules(dealer_hit_soft_17=True)
    s17 = make_rules(dealer_hit_soft_17=False)
    assert_streams_match(h17, strategy, codes, context="h17-draw")
    assert_streams_match(s17, strategy, codes, context="s17-stand")

    rec_h17 = cardsharp_core.play_card_stream(
        make_core_rules(h17), encode_strategy_table(BasicStrategy(), h17), bytes(codes)
    )
    rec_s17 = cardsharp_core.play_card_stream(
        make_core_rules(s17), encode_strategy_table(BasicStrategy(), s17), bytes(codes)
    )
    assert len(rec_h17[0].dealer_cards) > 2
    assert rec_s17[0].dealer_cards == [1, 6]


class _ShoeTracer:
    """Counts shuffle events on the Python shoe via method wrapping."""

    def __init__(self, shoe):
        self.shuffles = 0
        self.mid_round = 0
        orig_shuffle = shoe.shuffle
        orig_mid = shoe._reshuffle_discards_mid_round

        def counting_shuffle():
            self.shuffles += 1
            orig_shuffle()

        def counting_mid():
            self.mid_round += 1
            orig_mid()

        shoe.shuffle = counting_shuffle
        shoe._reshuffle_discards_mid_round = counting_mid


def python_shoe_trace(num_decks, penetration, burn_cards, deals_per_round):
    shoe = Shoe(num_decks=num_decks, penetration=penetration, burn_cards=burn_cards)
    tracer = _ShoeTracer(shoe)  # attached post-construction: init shuffle excluded
    trace = []
    for deals in deals_per_round:
        shoe.begin_round()
        shuffles_before = tracer.shuffles
        for _ in range(deals):
            shoe.deal()
        shoe.end_round()
        trace.append((shuffles_before, tracer.mid_round))
    return trace


@pytest.mark.parametrize(
    "num_decks,penetration,burn,pattern,seed",
    [
        (6, 0.75, 0, "constant-6", 0),
        (6, 0.75, 2, "constant-6", 0),
        (1, 0.5, 0, "constant-5", 0),
        (2, 0.9, 0, "random", 21),
        (6, 0.25, 0, "random", 22),
        (1, 1.0, 0, "constant-30", 0),  # forces mid-round exhaustion
        (1, 0.999, 1, "random-large", 23),
    ],
)
def test_shuffle_timing_parity(num_decks, penetration, burn, pattern, seed):
    """Shuffle epochs depend only on consumption counts, so both shoes must
    shuffle before exactly the same rounds and recycle discards mid-round
    at exactly the same rounds. This is the cut-card-semantics gate that
    card-stream injection cannot reach."""
    rng = random.Random(seed)
    if pattern == "constant-6":
        deals = [6] * 80
    elif pattern == "constant-5":
        deals = [5] * 40
    elif pattern == "constant-30":
        deals = [30] * 10
    elif pattern == "random-large":
        deals = [rng.randint(10, 30) for _ in range(30)]
    else:
        deals = [rng.randint(4, 12) for _ in range(60)]

    py_trace = python_shoe_trace(num_decks, penetration, burn, deals)
    rs_trace = cardsharp_core.trace_shoe(num_decks, penetration, burn, deals, seed=1)
    assert py_trace == [tuple(t) for t in rs_trace], (
        f"shuffle timing diverged for decks={num_decks} pen={penetration} "
        f"burn={burn} pattern={pattern}"
    )
    if pattern == "constant-30":
        assert any(mid > 0 for _, mid in py_trace), "exhaustion case never triggered"
