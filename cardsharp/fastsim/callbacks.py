"""Drive classic Rust rounds with Python strategy callbacks."""

import random
from types import SimpleNamespace

from cardsharp.blackjack.action import Action
from cardsharp.blackjack.actor import Player
from cardsharp.blackjack.hand import BlackjackHand
from cardsharp.blackjack.stats import SimulationStats
from cardsharp.common.card import Card, Rank, Suit
from cardsharp.common.io_interface import DummyIOInterface
from cardsharp.fastsim.session import open_session


def _rank_hand(codes, *, is_split=False):
    hand = BlackjackHand(is_split=is_split)
    for code in codes:
        hand.add_card(Card(Suit.SPADES, Rank(code)))
    return hand


def _answer(step, rules, names, strategy, io):
    snapshot = step.players[step.seat]
    dealer_hand = _rank_hand(step.dealer_cards)
    game = SimpleNamespace(
        rules=rules, dealer=SimpleNamespace(current_hand=dealer_hand)
    )
    player = Player(names[step.seat], io, strategy, initial_money=snapshot.money)
    player.game = game
    player.current_hand_index = step.hand_index
    hands = snapshot.hands
    player.hands = [_rank_hand(codes, is_split=len(hands) > 1) for codes in hands]
    player.bets = snapshot.bets
    player.insurance = snapshot.insurance
    player.hand_done = snapshot.hand_done
    player.action_history = [
        [Action(action) for action in history] for history in snapshot.actions
    ]
    if step.phase == "insurance":
        return "insure" if strategy.decide_insurance(player) else "decline"

    player._cached_valid_actions = [Action(action) for action in step.valid_actions]
    action = player.decide_action(dealer_hand.cards[0])
    if step.phase == "early_surrender":
        return "surrender" if action == Action.SURRENDER else "stand"
    return action.value


def run_callback_batch(
    rules,
    strategy,
    num_rounds,
    seed,
    n_players,
    initial_bankroll,
    shuffle_type,
    shuffle_count,
    round_earnings,
):
    from cardsharp.blackjack.blackjack import generate_player_names

    random.seed(seed)
    names = generate_player_names(n_players)
    io = DummyIOInterface()
    stats = SimulationStats()
    bankrolls = [initial_bankroll] * n_players
    session = open_session(
        rules,
        n_players=n_players,
        bankroll=initial_bankroll,
        seed=seed,
        shuffle_type=shuffle_type,
        shuffle_count=shuffle_count,
        strategy_callbacks=True,
    )
    try:
        for _ in range(num_rounds):
            bets = [
                strategy.get_bet_amount(rules.min_bet, rules.max_bet, money)
                for money in bankrolls
            ]
            step = session.begin_round(bets, bankrolls=bankrolls)
            while step.phase != "round_over":
                step = session.apply(_answer(step, rules, names, strategy, io))

            players = step.result.players
            net = sum(player.net for player in players)
            initial = sum(player.initial_bet for player in players)
            total = sum(player.total_bet for player in players)
            stats.games_played += 1
            for player in players:
                winners = player.winners
                stats.player_wins += winners.count("player")
                stats.dealer_wins += winners.count("dealer")
                stats.draws += winners.count("draw")
            if initial > 0:
                stats.record_round(net, initial, total)
            if round_earnings is not None:
                round_earnings.append(net)
    finally:
        session.close()
    return stats
