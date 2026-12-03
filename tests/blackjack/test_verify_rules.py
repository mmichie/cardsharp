"""Fixed-card checks through the rule verifier's Rust session driver."""

from copy import copy
import sys

import pytest

from cardsharp.blackjack.rules import Rules
from cardsharp.blackjack.strategy import BasicStrategy
from cardsharp.fastsim import CORE_AVAILABLE, open_session
from cardsharp.tools import verify_rules


pytestmark = pytest.mark.skipif(
    not CORE_AVAILABLE, reason="cardsharp-core extension not built"
)


def play(cards, rules, bet=10, *, force_surrender=False, checked_rules=None):
    session = open_session(rules, cards=cards)
    try:
        return verify_rules.play_verified_round(
            session,
            checked_rules or rules,
            BasicStrategy(),
            bet,
            force_surrender=force_surrender,
        )
    finally:
        session.close()


@pytest.mark.parametrize(
    "cards,winner,net",
    [
        ([10, 7, 6, 4, 13], "dealer", -10),  # Player busts; dealer stops on 11.
        ([1, 13, 10, 1], "draw", 0),  # Both have natural blackjack.
        ([1, 6, 13, 5], "player", 12),  # Natural paid at 6:5; dealer stops on 11.
    ],
)
def test_terminal_hands_leave_dealer_at_two_cards(cards, winner, net):
    result, surrendered, violations = play(
        cards, Rules(dealer_peek=True, blackjack_payout=1.2)
    )
    assert not surrendered
    assert result.dealer_cards == cards[1:4:2]
    assert result.players[0].winners == [winner]
    assert result.players[0].net == net
    assert not any(violations.values())


@pytest.mark.parametrize("early", [False, True])
def test_odd_bet_surrender_returns_exact_half(early):
    # Early surrender holds against dealer blackjack; late surrender below
    # 17 removes the need for a dealer total.
    cards = [10, 1, 6, 13] if early else [10, 6, 6, 5]
    result, surrendered, violations = play(
        cards,
        Rules(
            dealer_peek=True,
            allow_surrender=True,
            allow_early_surrender=early,
            allow_late_surrender=not early,
        ),
        bet=15,
        force_surrender=True,
    )
    assert surrendered
    assert result.dealer_cards == cards[1:4:2]
    assert result.players[0].net == -7.5
    assert not any(violations.values())


@pytest.mark.parametrize("das", [False, True])
def test_double_after_split_is_checked_for_both_hands(das):
    cards = [8, 6, 8, 10, 3, 3, 10, 10, 5]
    result, _, violations = play(
        cards, Rules(dealer_peek=True, allow_double_after_split=das)
    )
    player = result.players[0]
    assert player.hands == [[8, 3, 10], [8, 3, 10]]
    assert ["double" in actions for actions in player.actions] == [das, das]
    assert player.total_bet == (40 if das else 20)
    assert not any(violations.values())


def test_verifier_flags_wrong_dealer_stop_double_option_and_settlement():
    _, _, dealer_check = play(
        [10, 1, 8, 6],
        Rules(dealer_peek=True, dealer_hit_soft_17=False),
        checked_rules=Rules(dealer_peek=True, dealer_hit_soft_17=True),
    )
    assert dealer_check["dealer"] == ["Dealer stopped on 17 when a hit was required"]

    _, _, double_check = play(
        [8, 6, 8, 10, 3, 3, 10, 10, 5],
        Rules(dealer_peek=True, allow_double_after_split=True),
        checked_rules=Rules(dealer_peek=True, allow_double_after_split=False),
    )
    assert double_check["player_option"] == [
        "Hand 1 had unexpected double option",
        "Hand 2 had unexpected double option",
    ]

    _, _, payout_check = play(
        [1, 6, 13, 5],
        Rules(dealer_peek=True, blackjack_payout=1.2),
        checked_rules=Rules(dealer_peek=True, blackjack_payout=1.5),
    )
    assert payout_check["payout"] == ["Expected net payout $15.00, got $12.00"]


@pytest.mark.parametrize("engine_hits_soft_17", [True, False])
def test_cli_reports_and_returns_the_verdict(
    monkeypatch, capsys, tmp_path, engine_hits_soft_17
):
    def fixed_session(rules, **kwargs):
        engine_rules = copy(rules)
        engine_rules.dealer_hit_soft_17 = engine_hits_soft_17
        return open_session(engine_rules, cards=[10, 1, 8, 6, 2], **kwargs)

    output = tmp_path / "verification.txt"
    monkeypatch.setattr(verify_rules, "open_session", fixed_session)
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "verify_rules",
            "--dealer_hit_soft_17",
            "--num_games",
            "1",
            "--summary_only",
            "--output_file",
            str(output),
        ],
    )
    status = verify_rules.main()
    assert status == int(not engine_hits_soft_17)
    summary = capsys.readouterr().out
    assert "Engine: Rust session" in summary
    assert ("PASS" if engine_hits_soft_17 else "FAIL") in summary
    assert f"Rule violations: {status}" in output.read_text()
