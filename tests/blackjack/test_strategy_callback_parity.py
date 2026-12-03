"""Fixed-shoe comparison of stateful Strategy calls across round engines."""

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
from cardsharp.fastsim import CORE_AVAILABLE, open_session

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
    codes = [8, 6, 8, 10, 3, 10, 10, 5]  # Split, double, stand.
    codes += [10, 1, 9, 13]  # Buy insurance against a dealer blackjack.
    codes += [10, 10, 6, 7]  # Surrender an odd wager.
    codes += [4, 9, 6, 8, 5, 6]  # Hit twice and stand.
    codes += [10, 1, 8, 7]  # Decline insurance and push against soft 18.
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
