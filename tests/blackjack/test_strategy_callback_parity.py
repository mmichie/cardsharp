"""Compare stateful Strategy calls across round engines on identical shoes."""

import random
from itertools import zip_longest
from types import SimpleNamespace
from typing import NamedTuple

import pytest

from cardsharp.blackjack.action import Action
from cardsharp.blackjack.actor import Player
from cardsharp.blackjack.blackjack import BlackjackGame
from cardsharp.blackjack.hand import BlackjackHand
from cardsharp.blackjack.rules import Rules
from cardsharp.blackjack.strategy import Strategy
from cardsharp.common.card import Card, Rank, Suit
from cardsharp.common.io_interface import DummyIOInterface
from cardsharp.common.shoe import Shoe
from cardsharp.fastsim import CORE_AVAILABLE, open_session, resolve_engine, simulate
from cardsharp.fastsim import callbacks
from cardsharp.fastsim.encoding import cardsharp_core

pytestmark = pytest.mark.skipif(not CORE_AVAILABLE, reason="cardsharp-core unavailable")


class RoundOutcome(NamedTuple):
    opening_bet: float
    total_bet: float
    net: float
    bankroll: float
    hands: tuple
    win_loss_draw: tuple
    actions: tuple
    dealer_cards: tuple
    cards_consumed: int


def card(code):
    return Card(Suit.SPADES, Rank(code))


def ranks(hand):
    return tuple(c.rank.value for c in hand.cards)


class StatefulStrategy(Strategy):
    def __init__(self):
        self.rounds = 0
        self.calls = []

    def get_bet_amount(self, min_bet, max_bet, player_money):
        bet = min(min_bet + 5 * self.rounds, max_bet, player_money)
        self.rounds += 1
        self.calls.append(("bet", min_bet, max_bet, player_money, bet))
        return bet

    def decide_insurance(self, player):
        insure = self.rounds % 2 == 0
        self.calls.append(
            (
                "insurance",
                ranks(player.current_hand),
                player.money,
                tuple(player.bets),
                insure,
            )
        )
        return insure

    def decide_action(self, player, dealer_up_card, game=None):
        assert player.game is game
        hand = player.current_hand
        legal = tuple(player.valid_actions)
        if Action.SPLIT in legal:
            action = Action.SPLIT
        elif hand.value() == 11 and Action.DOUBLE in legal:
            action = Action.DOUBLE
        elif hand.value() == 16 and Action.SURRENDER in legal:
            action = Action.SURRENDER
        elif hand.value() < 17 and Action.HIT in legal:
            action = Action.HIT
        else:
            action = Action.STAND
        self.calls.append(
            (
                "play",
                dealer_up_card.rank.value,
                player.current_hand_index,
                tuple(map(ranks, player.hands)),
                hand.is_split,
                tuple(player.bets),
                player.money,
                legal,
                action,
            )
        )
        return action


def legacy_shoe(rules, codes):
    shoe = Shoe(num_decks=rules.num_decks, penetration=1)
    shoe.cards = [card(code) for code in codes]
    shoe.next_card_index = 0
    shoe.total_cards = len(codes)
    shoe.reshuffle_point = len(codes) + 1
    return shoe


def standard_stream():
    codes = [8, 6, 8, 10, 3, 10, 10, 5]  # Split, double, stand.
    codes += [10, 1, 9, 13]  # Buy insurance against a dealer blackjack.
    codes += [10, 10, 6, 7]  # Surrender an odd wager.
    codes += [4, 9, 6, 8, 5, 6]  # Hit twice and stand.
    codes += [10, 1, 8, 7]  # Decline insurance and push against soft 18.
    return codes


def python_round(rules, shoe, strategy, bankroll):
    io = DummyIOInterface()
    game = BlackjackGame(rules, io, shoe)
    player = Player("Player", io, strategy, initial_money=bankroll)
    game.add_player(player)
    start = shoe.next_card_index
    game.play_round()
    return RoundOutcome(
        player.initial_bets,
        player.total_bets,
        player.money - bankroll,
        player.money,
        tuple(map(ranks, player.hands)),
        (game.stats.player_wins, game.stats.dealer_wins, game.stats.draws),
        tuple(tuple(action.value for action in hand) for hand in player.action_history),
        ranks(game.dealer.current_hand),
        shoe.next_card_index - start,
    )


def rust_round(rules, session, strategy, fresh_bankroll=None):
    """Project only the callback fields exercised by this strategy."""
    bankroll = session.money[0] if fresh_bankroll is None else fresh_bankroll
    bet = strategy.get_bet_amount(rules.min_bet, rules.max_bet, bankroll)
    if fresh_bankroll is None:
        step = session.begin_round([bet])
    else:
        step = session.begin_round([bet], bankrolls=[fresh_bankroll])
    game = SimpleNamespace(rules=rules)
    while step.phase != "round_over":
        (upcard,) = step.dealer_cards
        seat = step.players[step.seat]
        hands = [BlackjackHand(is_split=len(seat.hands) > 1) for _ in seat.hands]
        for hand, codes in zip(hands, seat.hands, strict=True):
            for code in codes:
                hand.add_card(card(code))
        player = SimpleNamespace(
            game=game,
            hands=hands,
            current_hand_index=step.hand_index,
            current_hand=hands[step.hand_index],
            bets=seat.bets,
            money=seat.money,
        )
        if step.phase == "insurance":
            action = "insure" if strategy.decide_insurance(player) else "decline"
        else:
            assert step.phase in ("early_surrender", "decision")
            player.valid_actions = [Action(name) for name in step.valid_actions]
            action = strategy.decide_action(player, card(upcard), game).value
        step = session.apply(action)
    (player,) = step.result.players
    assert session.money == [player.money]
    winners = player.winners
    return RoundOutcome(
        player.initial_bet,
        player.total_bet,
        player.net,
        player.money,
        tuple(map(tuple, player.hands)),
        (winners.count("player"), winners.count("dealer"), winners.count("draw")),
        tuple(map(tuple, player.actions)),
        tuple(step.result.dealer_cards),
        step.result.cards_consumed,
    )


@pytest.mark.parametrize(
    "carry_bankroll", [False, True], ids=["fresh-bankroll", "carry-bankroll"]
)
def test_stateful_strategy_matches_on_fixed_shoe(carry_bankroll):
    rules = Rules(
        min_bet=11,
        max_bet=21,
        dealer_peek=True,
        allow_insurance=True,
        allow_surrender=True,
        allow_split=True,
        allow_double_after_split=True,
    )
    codes = standard_stream()
    shoe = legacy_shoe(rules, codes)
    legacy_strategy = StatefulStrategy()
    rust_strategy = StatefulStrategy()
    opening_money = 100
    fresh_bankroll = None if carry_bankroll else opening_money
    session = open_session(rules, bankroll=opening_money, cards=codes)
    try:
        for expected in [
            (11, 33, -11),
            (16, 24, 0),
            (21, 21, -10.5),
            (21, 21, 21),
            (21, 21, 0),
        ]:
            reference = python_round(rules, shoe, legacy_strategy, opening_money)
            actual = rust_round(rules, session, rust_strategy, fresh_bankroll)
            assert actual == reference
            assert (actual.opening_bet, actual.total_bet, actual.net) == expected
            assert rust_strategy.calls == legacy_strategy.calls
            if carry_bankroll:
                opening_money = reference.bankroll
        assert shoe.next_card_index == len(codes)
    finally:
        session.close()


def test_early_surrender_prompt_changes_custom_strategy_choice():
    rules = Rules(
        min_bet=11,
        dealer_peek=True,
        allow_split=True,
        allow_surrender=True,
        allow_early_surrender=True,
    )
    codes = [8, 10, 8, 1]  # Pair of eights against a dealer natural.
    legacy_strategy = StatefulStrategy()
    rust_strategy = StatefulStrategy()
    reference = python_round(rules, legacy_shoe(rules, codes), legacy_strategy, 100)
    session = open_session(rules, bankroll=100, cards=codes)
    try:
        actual = rust_round(rules, session, rust_strategy)
    finally:
        session.close()

    # Python presents the regular action list and treats SPLIT as declining
    # early surrender. A direct mapping of Rust's prompt changes the choice.
    assert legacy_strategy.calls[-1][-1] == Action.SPLIT
    assert rust_strategy.calls[-1][-2:] == (
        (Action.STAND, Action.SURRENDER),
        Action.SURRENDER,
    )
    assert reference.net == -11
    assert actual.net == -5.5


def test_unaffordable_insurance_skips_rust_prompt_but_calls_legacy_strategy():
    rules = Rules(min_bet=11, dealer_peek=True, allow_insurance=True)
    codes = [10, 1, 9, 13]
    bankroll = 15  # Four dollars left after betting, insurance would cost $5.50.
    legacy_strategy = StatefulStrategy()
    rust_strategy = StatefulStrategy()
    reference = python_round(
        rules, legacy_shoe(rules, codes), legacy_strategy, bankroll
    )
    session = open_session(rules, bankroll=bankroll, cards=codes)
    try:
        actual = rust_round(rules, session, rust_strategy)
    finally:
        session.close()

    assert actual == reference
    assert actual.net == -11
    assert [call[0] for call in legacy_strategy.calls] == ["bet", "insurance"]
    assert rust_strategy.calls == legacy_strategy.calls[:1]


class SessionStrategy(StatefulStrategy):
    supports_session_callbacks = True

    def __init__(self):
        super().__init__()
        self.play_context = []
        self.dealer_views = []

    def decide_action(self, player, dealer_up_card, game=None):
        self.dealer_views.append(ranks(game.dealer.current_hand))
        self.play_context.append(
            (
                player.name,
                tuple(map(tuple, player.action_history)),
                tuple(player.hand_done),
                player.insurance,
            )
        )
        return super().decide_action(player, dealer_up_card, game)


class InsuranceAwareStrategy(SessionStrategy):
    def __init__(self):
        super().__init__()
        self.insurance_offers = 0

    def decide_insurance(self, player):
        self.insurance_offers += 1
        return True  # The engine must reject the unaffordable charge.

    def get_bet_amount(self, min_bet, max_bet, player_money):
        bet = min_bet + self.insurance_offers
        self.calls.append(("bet", min_bet, max_bet, player_money, bet))
        return bet


@pytest.mark.skipif(
    not getattr(cardsharp_core, "STRATEGY_CALLBACKS", False),
    reason="cardsharp-core callback support unavailable",
)
@pytest.mark.parametrize(
    "codes,rules_kwargs,bankroll,seats,strategy_type,expected",
    [
        pytest.param(
            standard_stream(),
            {},
            100,
            1,
            SessionStrategy,
            [-11, 0, -10.5, 21, 0],
            id="stateful",
        ),
        pytest.param(
            [8, 10, 8, 1, 10, 10, 6, 1],
            {"allow_early_surrender": True},
            100,
            1,
            SessionStrategy,
            [-11, -8],
            id="early-surrender",
        ),
        pytest.param(
            [10, 1, 9, 13, 10, 9, 8, 8],
            {},
            15,
            1,
            InsuranceAwareStrategy,
            [-11, 12],
            id="unaffordable-insurance",
        ),
        pytest.param(
            [8, 10, 6, 8, 9, 10, 3, 10, 10, 5],
            {},
            100,
            2,
            SessionStrategy,
            [-27],
            id="two-seats",
        ),
    ],
)
def test_simulate_custom_strategy_parity(
    monkeypatch, codes, rules_kwargs, bankroll, seats, strategy_type, expected
):
    rules = Rules(
        min_bet=11,
        max_bet=21,
        dealer_peek=True,
        allow_insurance=True,
        allow_surrender=True,
        allow_split=True,
        allow_double_after_split=True,
        **rules_kwargs,
    )
    shoe = legacy_shoe(rules, codes)
    monkeypatch.setattr("cardsharp.common.shoe.Shoe", lambda **_: shoe)

    def fixed_session(rules, **kwargs):
        assert kwargs["strategy_callbacks"]
        return open_session(rules, cards=codes, **kwargs)

    monkeypatch.setattr(callbacks, "open_session", fixed_session)
    legacy_strategy, rust_strategy = strategy_type(), strategy_type()
    options = dict(
        seed=7, n_players=seats, initial_bankroll=bankroll, needs_per_round=True
    )
    reference = simulate(
        rules, legacy_strategy, len(expected), engine="python", **options
    )
    actual = simulate(rules, rust_strategy, len(expected), **options)

    assert reference.engine == "python"
    assert actual.engine == "fast"
    assert actual.round_earnings == reference.round_earnings == expected
    assert actual.stats.report() == pytest.approx(reference.stats.report())
    assert rust_strategy.calls == legacy_strategy.calls
    assert rust_strategy.play_context == legacy_strategy.play_context
    assert rust_strategy.dealer_views == [
        (cards[0],) for cards in legacy_strategy.dealer_views
    ]
    assert shoe.next_card_index == len(codes)


def test_strategy_callbacks_require_opt_in_and_core_support(monkeypatch):
    rules = Rules()
    assert not resolve_engine(rules, StatefulStrategy()).use_core
    monkeypatch.delattr(cardsharp_core, "STRATEGY_CALLBACKS", raising=False)
    assert not resolve_engine(rules, SessionStrategy()).use_core


class ShoeParityStrategy(SessionStrategy):
    def __init__(self, seats):
        super().__init__()
        self.seats = seats
        self.trace = []

    def get_bet_amount(self, min_bet, max_bet, player_money):
        round_index, seat = divmod(self.rounds, self.seats)
        bet = min(min_bet + (self.rounds + len(self.trace)) % 11, max_bet, player_money)
        self.rounds += 1
        self.trace.append((round_index + 1, f"seat {seat + 1}", "bet", bet))
        return bet

    def record_decision(self, player, *context):
        round_number = (self.rounds - 1) // self.seats + 1
        self.trace.append((round_number, player.name, *context, self.calls[-1]))

    def decide_insurance(self, player):
        decision = super().decide_insurance(player)
        self.record_decision(player)
        return decision

    def decide_action(self, player, dealer_up_card, game=None):
        action = super().decide_action(player, dealer_up_card, game)
        self.record_decision(player, self.play_context[-1])
        return action


def trace_python_rounds(monkeypatch, settlements):
    play_round = BlackjackGame.play_round

    def traced_round(game):
        start = game.shoe.next_card_index
        play_round(game)
        settlements.append(
            (
                game.shoe.next_card_index - start,
                tuple(
                    (player.initial_bets, player.total_bets, player.money)
                    for player in game.players
                ),
            )
        )

    monkeypatch.setattr(BlackjackGame, "play_round", traced_round)


def trace_rust_session(session, settlements):
    def record(step):
        if step.phase == "round_over":
            settlements.append(
                (
                    step.result.cards_consumed,
                    tuple(
                        (player.initial_bet, player.total_bet, player.money)
                        for player in step.result.players
                    ),
                )
            )
        return step

    return SimpleNamespace(
        begin_round=lambda *args, **kwargs: record(
            session.begin_round(*args, **kwargs)
        ),
        apply=lambda action: record(session.apply(action)),
        close=session.close,
    )


class ScriptedRoundStrategy(Strategy):
    supports_session_callbacks = True

    def __init__(self, actions):
        self.actions = iter(actions)
        self.legal_actions = []

    def decide_action(self, player, dealer_up_card, game=None):
        self.legal_actions.append(tuple(player.valid_actions))
        action = next(self.actions)
        assert action in player.valid_actions
        return action

    def decide_insurance(self, player):
        return True


@pytest.mark.skipif(
    not getattr(cardsharp_core, "STRATEGY_CALLBACKS", False),
    reason="cardsharp-core callback support unavailable",
)
@pytest.mark.parametrize(
    "codes,actions,bankroll,overrides,net,settlement,expected_legal",
    [
        # Player doubles hard 12 and busts. Dealer 15 leaves the next card alone.
        pytest.param(
            [10, 6, 2, 9, 13, 3],
            [Action.DOUBLE],
            100,
            {},
            -22,
            (5, ((11, 22, 78),)),
            [("hit", "stand", "double", "surrender")],
            id="doubled-bust-dealer-does-not-draw",
        ),
        # The second seat stands on 19, so the dealer must hit from 15 to 18.
        pytest.param(
            [10, 10, 6, 2, 9, 9, 13, 3],
            [Action.DOUBLE, Action.STAND],
            100,
            {},
            -11,
            (8, ((11, 22, 78), (11, 11, 111))),
            [("hit", "stand", "double", "surrender")] * 2,
            id="doubled-bust-dealer-draws-for-other-seat",
        ),
        # Remaining bankroll is 25 - 11 - 5.50 = 8.50, short of the $11 double.
        pytest.param(
            [5, 1, 6, 6, 10],
            [Action.HIT, Action.HIT, Action.STAND],
            25,
            {
                "dealer_peek": False,
                "allow_early_surrender": True,
                "dealer_hit_soft_17": False,
            },
            5.5,
            (5, ((11, 16.5, 30.5),)),
            [("hit", "stand", "surrender")] * 2 + [("hit", "stand")],
            id="insurance-removes-double-from-early-and-regular-prompts",
        ),
        # A pair with a zero split limit cannot split, even at the early prompt.
        pytest.param(
            [9, 10, 9, 7],
            [Action.STAND, Action.STAND],
            100,
            {"allow_early_surrender": True, "allow_surrender": False, "max_splits": 0},
            11,
            (4, ((11, 11, 111),)),
            [("hit", "stand", "double")] * 2,
            id="zero-split-limit-and-no-surrender",
        ),
    ],
)
def test_simulate_custom_strategy_branch_cases(
    monkeypatch, codes, actions, bankroll, overrides, net, settlement, expected_legal
):
    rules = Rules(**{"dealer_peek": True, "min_bet": 11, **overrides})
    shoe = legacy_shoe(rules, codes)
    monkeypatch.setattr("cardsharp.common.shoe.Shoe", lambda **_: shoe)
    legacy_settlements, rust_settlements = [], []
    trace_python_rounds(monkeypatch, legacy_settlements)

    def fixed_session(rules, **kwargs):
        return trace_rust_session(
            open_session(rules, cards=codes, **kwargs), rust_settlements
        )

    monkeypatch.setattr(callbacks, "open_session", fixed_session)
    for engine in ("python", "fast"):
        strategy = ScriptedRoundStrategy(actions)
        result = simulate(
            rules,
            strategy,
            1,
            engine=engine,
            seed=7,
            n_players=len(settlement[1]),
            initial_bankroll=bankroll,
            needs_per_round=True,
        )
        assert result.engine == engine
        assert result.round_earnings == [net]
        assert [
            tuple(action.value for action in legal) for legal in strategy.legal_actions
        ] == expected_legal

    assert legacy_settlements == rust_settlements == [settlement]


@pytest.mark.skipif(
    not getattr(cardsharp_core, "STRATEGY_CALLBACKS", False),
    reason="cardsharp-core callback support unavailable",
)
# Seed 24 deals an ace resplit under the split-ace rules below.
@pytest.mark.parametrize("seed", [*range(12), 24])
@pytest.mark.parametrize(
    "seats,bankroll,overrides",
    [
        pytest.param(3, 100, {"dealer_peek": True}, id="peek"),
        pytest.param(3, 100, {"allow_obo": True}, id="no-peek-obo"),
        pytest.param(2, 100, {"allow_obo": False}, id="no-peek-full-loss"),
        pytest.param(2, 17, {"dealer_peek": True}, id="tight-bankroll"),
        pytest.param(
            2,
            100,
            {"dealer_peek": True, "allow_early_surrender": True},
            id="early-surrender",
        ),
        pytest.param(
            2,
            100,
            {"resplit_aces": True, "hit_split_aces": True, "five_card_charlie": True},
            id="ace-resplits-and-charlie",
        ),
    ],
)
def test_simulate_custom_strategy_seeded_shoe(
    monkeypatch, seed, seats, bankroll, overrides
):
    rules = Rules(
        num_decks=8,
        min_bet=11,
        max_bet=21,
        allow_double_after_split=True,
        allow_resplitting=True,
        **overrides,
    )
    codes = list(range(1, 14)) * (4 * rules.num_decks)
    random.Random(seed).shuffle(codes)
    shoe = legacy_shoe(rules, codes)
    monkeypatch.setattr("cardsharp.common.shoe.Shoe", lambda **_: shoe)
    legacy_settlements, rust_settlements = [], []
    trace_python_rounds(monkeypatch, legacy_settlements)

    def fixed_session(rules, **kwargs):
        return trace_rust_session(
            open_session(rules, cards=codes, **kwargs), rust_settlements
        )

    monkeypatch.setattr(callbacks, "open_session", fixed_session)
    legacy_strategy = ShoeParityStrategy(seats)
    rust_strategy = ShoeParityStrategy(seats)
    options = dict(
        seed=seed, n_players=seats, initial_bankroll=bankroll, needs_per_round=True
    )
    reference = simulate(rules, legacy_strategy, 20, engine="python", **options)
    actual = simulate(rules, rust_strategy, 20, **options)
    assert actual.engine == "fast"
    for expected, observed in zip_longest(legacy_strategy.trace, rust_strategy.trace):
        assert (
            observed == expected
        ), f"seed {seed}, round and seat {(expected or observed)[:2]}"
    for round_number, (expected, observed) in enumerate(
        zip(legacy_settlements, rust_settlements, strict=True), start=1
    ):
        expected_consumed, expected_seats = expected
        observed_consumed, observed_seats = observed
        assert (
            observed_consumed == expected_consumed
        ), f"seed {seed}, round {round_number}"
        for seat, (expected_bets, observed_bets) in enumerate(
            zip(expected_seats, observed_seats, strict=True), start=1
        ):
            assert (
                observed_bets == expected_bets
            ), f"seed {seed}, round {round_number}, seat {seat}"
    for round_number, (expected, observed) in enumerate(
        zip(reference.round_earnings, actual.round_earnings, strict=True), start=1
    ):
        assert observed == expected, f"seed {seed}, round {round_number}"
    assert actual.stats.report() == pytest.approx(reference.stats.report())
