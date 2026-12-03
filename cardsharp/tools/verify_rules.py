#!/usr/bin/env python
"""
Advanced Blackjack Rule Verification Tool

Play classic blackjack through the Rust session engine and verify dealer
draws, player options, and settlement against the configured rules.

Examples:
    # Basic verification with dealer hitting soft 17
    python -m cardsharp.tools.verify_rules --dealer_hit_soft_17 --num_games 100

    # Test different blackjack payouts
    python -m cardsharp.tools.verify_rules --blackjack_payout 1.2 --num_games 100

    # Test all rule variations
    python -m cardsharp.tools.verify_rules --dealer_hit_soft_17 --allow_double_after_split \
        --allow_resplitting --allow_surrender --num_games 200

    # Extensive validation with continuous shuffling and detailed stats
    python -m cardsharp.tools.verify_rules --dealer_hit_soft_17 --use_csm \
        --allow_surrender --detailed_stats --num_games 1000
"""

import argparse
import math
import statistics
import time
from collections import Counter
from types import SimpleNamespace

from cardsharp.blackjack.action import Action
from cardsharp.blackjack.hand import BlackjackHand
from cardsharp.blackjack.rules import Rules
from cardsharp.blackjack.strategy import BasicStrategy
from cardsharp.common.card import Card, Rank, Suit
from cardsharp.fastsim import open_session


BANKROLL = 1000.0
CARDS = {rank.value: Card(Suit.SPADES, rank) for rank in Rank if rank != Rank.JOKER}


def _hand(codes, *, is_split=False):
    hand = BlackjackHand(is_split=is_split)
    for code in codes:
        hand.add_card(CARDS[code])
    return hand


def _check_dealer(rules, cards, needs_total):
    dealer = _hand(cards[:2])
    violations = []
    for code in cards[2:]:
        if not needs_total or not rules.should_dealer_hit(dealer):
            violations.append(f"Dealer drew on {dealer.value()} when play should stop")
        dealer.add_card(CARDS[code])
    if needs_total and rules.should_dealer_hit(dealer):
        violations.append(f"Dealer stopped on {dealer.value()} when a hit was required")
    return dealer, violations


def _check_settlement(rules, player, hands, dealer, surrendered, bet):
    expected_wager = bet
    expected_net = -bet / 2 if surrendered else 0.0
    winners = []
    if not surrendered:
        expected_wager = 0.0
        for hand, actions in zip(hands, player.actions, strict=True):
            stake = 2 * bet if "double" in actions else bet
            expected_wager += stake
            if hand.is_blackjack or dealer.is_blackjack:
                comparison = hand.is_blackjack - dealer.is_blackjack
            elif hand.value() > 21:
                comparison = -1
            elif dealer.value() > 21:
                comparison = 1
            else:
                comparison = hand.value() - dealer.value()
            if comparison > 0:
                winners.append("player")
                expected_net += stake * (
                    rules.blackjack_payout if hand.is_blackjack else 1
                )
            elif comparison < 0:
                winners.append("dealer")
                expected_net -= stake
            else:
                winners.append("draw")

    violations = []
    if not surrendered and player.winners != winners:
        violations.append(f"Expected hand outcomes {winners}, got {player.winners}")
    for label, actual, expected in (
        ("opening wager", player.initial_bet, bet),
        ("total wager", player.total_bet, expected_wager),
        ("net payout", player.net, expected_net),
    ):
        if not math.isclose(actual, expected, rel_tol=0, abs_tol=1e-8):
            violations.append(f"Expected {label} ${expected:.2f}, got ${actual:.2f}")
    return violations


def play_verified_round(session, rules, strategy, bet, *, force_surrender=False):
    """Drive one round with a fresh bankroll and audit the Rust results."""
    game = SimpleNamespace(rules=rules)
    step = session.begin_round([bet], bankrolls=[BANKROLL])
    surrendered = False
    option_violations = []
    while step.phase != "round_over":
        if step.phase == "insurance":
            step = session.apply("decline")  # Basic strategy declines insurance.
            continue

        seat = step.players[step.seat]
        index = step.hand_index
        hand = _hand(seat.hands[index], is_split=len(seat.hands) > 1)
        valid = [Action(name) for name in step.valid_actions]
        if step.phase == "decision":
            affordable = seat.money >= seat.bets[index]
            split_ace = hand.is_split and hand.cards[0].rank == Rank.ACE
            expected_options = {
                Action.DOUBLE: affordable
                and not split_ace
                and rules.can_double_down(hand),
                Action.SPLIT: affordable
                and rules.can_split(hand)
                and rules.can_split_more(len(seat.hands)),
                Action.SURRENDER: len(hand.cards) == 2
                and rules.can_surrender(hand, not seat.actions[index]),
            }
            for action, expected in expected_options.items():
                if (action in valid) != expected:
                    offer = "missing" if expected else "unexpected"
                    option_violations.append(
                        f"Hand {index + 1} had {offer} {action.value} option"
                    )

        if force_surrender and Action.SURRENDER in valid:
            action = Action.SURRENDER
        else:
            player = SimpleNamespace(current_hand=hand, valid_actions=valid)
            action = strategy.decide_action(player, CARDS[step.dealer_cards[0]], game)
        surrendered |= action == Action.SURRENDER
        step = session.apply(action.value)

    result = step.result
    player = result.players[0]
    hands = [_hand(codes, is_split=len(player.hands) > 1) for codes in player.hands]
    needs_total = not surrendered and any(
        not hand.is_blackjack and hand.value() <= 21 for hand in hands
    )
    dealer, dealer_violations = _check_dealer(rules, result.dealer_cards, needs_total)
    payout_violations = _check_settlement(
        rules, player, hands, dealer, surrendered, bet
    )
    return (
        result,
        surrendered,
        {
            "dealer": dealer_violations,
            "player_option": option_violations,
            "payout": payout_violations,
        },
    )


def main():
    parser = argparse.ArgumentParser(
        description="Advanced verification of blackjack rules implementation"
    )

    # Game configuration
    parser.add_argument(
        "--num_games", type=int, default=100, help="Number of games to play"
    )
    parser.add_argument("--seed", type=int, help="Random seed for reproducible results")

    # Basic rules
    parser.add_argument(
        "--dealer_hit_soft_17", action="store_true", help="Dealer hits on soft 17"
    )
    parser.add_argument(
        "--num_decks", type=int, default=6, help="Number of decks in the shoe"
    )
    parser.add_argument(
        "--min_bet", type=float, default=10.0, help="Minimum bet allowed"
    )
    parser.add_argument(
        "--max_bet", type=float, default=500.0, help="Maximum bet allowed"
    )
    parser.add_argument(
        "--test_odd_bets",
        action="store_true",
        help="Test with odd-valued bets to verify correct surrender payout",
    )
    parser.add_argument(
        "--force_surrender_test",
        action="store_true",
        help="Force the strategy to surrender more frequently for testing",
    )
    parser.add_argument(
        "--blackjack_payout",
        type=float,
        default=1.5,
        help="Payout for blackjack (e.g., 1.5 for 3:2)",
    )
    parser.add_argument(
        "--use_csm", action="store_true", help="Use continuous shuffling machine"
    )
    parser.add_argument(
        "--penetration",
        type=float,
        default=0.75,
        help="Deck penetration before shuffling (0.0-1.0)",
    )

    # Player options
    parser.add_argument(
        "--allow_double_after_split",
        action="store_true",
        help="Allow doubling after splitting",
    )
    parser.add_argument(
        "--allow_resplitting", action="store_true", help="Allow resplitting"
    )
    parser.add_argument(
        "--allow_surrender", action="store_true", help="Allow surrender option"
    )
    parser.add_argument(
        "--allow_early_surrender",
        action="store_true",
        help="Allow early surrender (before dealer checks)",
    )
    parser.add_argument(
        "--allow_late_surrender",
        action="store_true",
        help="Allow late surrender (after dealer checks)",
    )
    parser.add_argument(
        "--max_splits", type=int, default=3, help="Maximum number of splits allowed"
    )
    parser.add_argument(
        "--insurance_payout",
        type=float,
        default=2.0,
        help="Payout ratio for insurance bets",
    )

    # Verification and output options
    parser.add_argument(
        "--detailed_stats",
        action="store_true",
        help="Show detailed statistical analysis",
    )
    parser.add_argument(
        "--verbose", action="store_true", help="Show details of each game"
    )
    parser.add_argument(
        "--summary_only",
        action="store_true",
        help="Show only the summary, not individual games",
    )
    parser.add_argument(
        "--check_house_edge",
        action="store_true",
        help="Calculate and verify expected house edge",
    )
    parser.add_argument(
        "--output_file", type=str, help="Save results to the specified file"
    )

    args = parser.parse_args()

    if args.num_games < 1:
        parser.error("--num_games must be positive")
    if not (math.isfinite(args.max_bet) and 0 < args.min_bet <= args.max_bet):
        parser.error("bet limits must be finite and 0 < min_bet <= max_bet")
    if args.min_bet > BANKROLL:
        parser.error(
            f"--min_bet must be at most the verification bankroll of ${BANKROLL:.2f}"
        )

    odd_bet = math.ceil(args.min_bet)
    odd_bet += 1 - odd_bet % 2
    if args.test_odd_bets and odd_bet > min(args.max_bet, BANKROLL):
        parser.error(
            "--test_odd_bets needs an affordable odd whole-dollar bet within the limits"
        )

    # Create rules based on arguments
    rules = Rules(
        blackjack_payout=args.blackjack_payout,
        dealer_hit_soft_17=args.dealer_hit_soft_17,
        allow_split=True,
        allow_double_down=True,
        allow_insurance=True,
        allow_surrender=args.allow_surrender
        or args.allow_early_surrender
        or args.allow_late_surrender,
        num_decks=args.num_decks,
        min_bet=args.min_bet,
        max_bet=args.max_bet,
        allow_late_surrender=args.allow_surrender or args.allow_late_surrender,
        allow_early_surrender=args.allow_early_surrender,
        allow_double_after_split=args.allow_double_after_split,
        allow_resplitting=args.allow_resplitting,
        dealer_peek=True,
        use_csm=args.use_csm,
        penetration=args.penetration,
        max_splits=args.max_splits,
        insurance_payout=args.insurance_payout,
    )

    print(f"Running {args.num_games} games with the following rules:")
    print(f"  Dealer hits soft 17: {rules.dealer_hit_soft_17}")
    print(f"  Number of decks: {rules.num_decks}")
    print(f"  Deck penetration: {args.penetration*100:.0f}%")
    print(f"  Blackjack payout: {rules.blackjack_payout}:1")
    print(f"  Double after split: {rules.allow_double_after_split}")
    print(f"  Resplitting allowed: {rules.allow_resplitting}")
    print(f"  Max splits: {rules.max_splits}")
    print(f"  Surrender allowed: {rules.allow_surrender}")
    if rules.allow_surrender:
        print(f"  Surrender type: {'Early' if rules.allow_early_surrender else 'Late'}")
    print(f"  Insurance payout: {rules.insurance_payout}:1")
    print(f"  Continuous shuffling: {rules.use_csm}")
    print(f"  Bet limits: ${rules.min_bet}-${rules.max_bet}")

    stats = Counter()
    stats["max_bankroll"] = stats["min_bankroll"] = BANKROLL
    dealer_values = []
    strategy = BasicStrategy()
    try:
        session = open_session(rules, bankroll=BANKROLL, seed=args.seed)
    except (RuntimeError, ValueError) as exc:
        parser.error(str(exc))

    print("Engine: Rust session")
    start_time = time.perf_counter()
    try:
        for game_num in range(args.num_games):
            test_round = game_num % 3 == 0
            bet = odd_bet if args.test_odd_bets and test_round else rules.min_bet
            if not args.summary_only:
                print(
                    f"\nGame {game_num + 1}/{args.num_games} (opening bet ${bet:.2f})"
                )

            result, surrendered, violations = play_verified_round(
                session,
                rules,
                strategy,
                bet,
                force_surrender=args.force_surrender_test and test_round,
            )
            player = result.players[0]
            dealer = _hand(result.dealer_cards)
            dealer_value = dealer.value()
            dealer_values.append(dealer_value)
            stats["dealer_busts"] += dealer_value > 21
            stats["dealer_soft_hands"] += dealer.is_soft
            stats["player_blackjacks"] += _hand(player.first_cards).is_blackjack
            stats["player_busts"] += sum(
                _hand(codes).value() > 21 for codes in player.hands
            )
            stats["splits"] += len(player.hands) > 1
            stats["split_hands"] += len(player.hands) - 1
            stats["doubles"] += sum(
                actions.count("double") for actions in player.actions
            )
            stats["surrenders"] += surrendered
            winners = ["dealer"] if surrendered else player.winners
            stats["player_wins"] += winners.count("player")
            stats["dealer_wins"] += winners.count("dealer")
            stats["pushes"] += winners.count("draw")
            stats["initial_bets"] += player.initial_bet
            stats["total_bets"] += player.total_bet
            stats["net_winnings"] += player.net
            stats["max_bankroll"] = max(stats["max_bankroll"], player.money)
            stats["min_bankroll"] = min(stats["min_bankroll"], player.money)
            if surrendered:
                stats["surrender_payout_violations"] += len(violations["payout"])
            for category, messages in violations.items():
                stats[f"{category}_violations"] += len(messages)
                if not args.summary_only:
                    for message in messages:
                        print(f"  VIOLATION: {message}")

            if not args.summary_only:
                print(f"  Player outcomes: {', '.join(winners)}. Net ${player.net:.2f}")
                print(
                    f"  Dealer final hand: {dealer_value}{' (soft)' if dealer.is_soft else ''}"
                )
                if surrendered:
                    print("  Player surrendered")
                if args.verbose:
                    print(f"  Player cards: {player.hands}. Actions: {player.actions}")
                    print(f"  Dealer cards: {result.dealer_cards}")
    finally:
        session.close()

    # Calculate elapsed time
    elapsed_time = time.perf_counter() - start_time
    total_games = args.num_games

    # Print comprehensive summary report
    print("\n===== Blackjack Rule Verification Report =====")
    print(f"Total games played: {total_games}")
    print(
        f"Time elapsed: {elapsed_time:.2f} seconds ({total_games/elapsed_time:.1f} games/second)"
    )

    # Game outcomes
    print("\nGame Outcomes:")
    print(
        f"  Player wins: {stats['player_wins']} ({stats['player_wins']/total_games*100:.1f}%)"
    )
    print(
        f"  Dealer wins: {stats['dealer_wins']} ({stats['dealer_wins']/total_games*100:.1f}%)"
    )
    print(f"  Pushes: {stats['pushes']} ({stats['pushes']/total_games*100:.1f}%)")
    print(
        f"  Player blackjacks: {stats['player_blackjacks']} ({stats['player_blackjacks']/total_games*100:.1f}%)"
    )

    # Player actions
    print("\nPlayer Actions:")
    print(f"  Blackjacks: {stats['player_blackjacks']}")
    print(f"  Splits: {stats['splits']}")
    print(f"  Split hands played: {stats['split_hands']}")
    print(f"  Double downs: {stats['doubles']}")
    print(f"  Surrenders: {stats['surrenders']}")
    print("  Insurance taken: 0")
    print(
        f"  Player busts: {stats['player_busts']} ({stats['player_busts']/total_games*100:.1f}%)"
    )

    # Dealer statistics
    print("\nDealer Statistics:")
    print(
        f"  Dealer busts: {stats['dealer_busts']} ({stats['dealer_busts']/total_games*100:.1f}%)"
    )
    print(
        f"  Dealer soft hands: {stats['dealer_soft_hands']} ({stats['dealer_soft_hands']/total_games*100:.1f}%)"
    )

    # Financial results
    total_bets = stats["total_bets"]
    initial_bets = stats["initial_bets"]
    net_winnings = stats["net_winnings"]
    house_edge = -net_winnings / initial_bets * 100 if initial_bets > 0 else 0
    print("\nFinancial Results:")
    print(f"  Total wagered: ${total_bets:.2f}")
    print(f"  Opening wagers: ${initial_bets:.2f}")
    print(f"  Net player profit: ${net_winnings:.2f}")
    print(f"  House edge: {house_edge:.2f}%")
    print(
        f"  Bankroll range: ${stats['min_bankroll']:.2f} - ${stats['max_bankroll']:.2f}"
    )

    # Verification results
    rule_violation_count = (
        stats["dealer_violations"]
        + stats["player_option_violations"]
        + stats["payout_violations"]
    )
    print("\nRule Violations:")
    print(f"  Dealer action violations: {stats['dealer_violations']}")
    print(f"  Player options violations: {stats['player_option_violations']}")
    print(f"  Payout violations: {stats['payout_violations']}")

    # Special verification report for surrender if tested
    if stats["surrenders"] > 0:
        print("\nSurrender Verification:")
        print(f"  Total surrenders: {stats['surrenders']}")
        if args.test_odd_bets:
            print("  Odd-bet testing: Enabled (testing exact half-bet refunds)")
        surrender_violations = stats["surrender_payout_violations"]
        if surrender_violations == 0:
            print("  ✓ All surrender payouts were correctly calculated")
        else:
            print(f"  ✗ Found {surrender_violations} surrender payout violations")
            print(
                "  Note: Surrender should refund exactly half the bet, using floating-point division"
            )

    # Show dealer hand value distribution if requested
    if args.detailed_stats:
        print("\nDealer Final Hand Distribution:")
        print(f"  Average dealer hand: {sum(dealer_values)/len(dealer_values):.1f}")
        print(f"  Median dealer hand: {statistics.median(dealer_values):.1f}")
        print(f"  Most common values: {Counter(dealer_values).most_common(3)}")

        # Count hands by value range
        value_ranges = {
            "17": sum(1 for v in dealer_values if v == 17),
            "18": sum(1 for v in dealer_values if v == 18),
            "19": sum(1 for v in dealer_values if v == 19),
            "20": sum(1 for v in dealer_values if v == 20),
            "21": sum(1 for v in dealer_values if v == 21),
            "Bust": sum(1 for v in dealer_values if v > 21),
        }

        for value, count in value_ranges.items():
            print(f"  {value}: {count} ({count/len(dealer_values)*100:.1f}%)")

    # Overall verdict
    if rule_violation_count == 0:
        print("\n✅ PASS: No rule violations detected.")
    else:
        print(f"\n❌ FAIL: {rule_violation_count} rule violations detected.")

    # Write output to file if requested
    if args.output_file:
        try:
            with open(args.output_file, "w") as f:
                f.write("Blackjack Rule Verification Report\n")
                f.write(f"Rules tested: {vars(args)}\n")
                f.write(f"Games played: {total_games}\n")
                f.write(f"House edge: {house_edge:.2f}%\n")
                f.write(f"Rule violations: {rule_violation_count}\n")
        except Exception as e:
            print(f"Error writing output file: {str(e)}")

    return int(rule_violation_count > 0)


if __name__ == "__main__":
    raise SystemExit(main())
