//! One complete round of classic blackjack.
//!
//! This is a straight-line transliteration of the Python engine's state
//! flow (PlacingBets -> Dealing -> OfferInsurance -> PlayersTurn ->
//! DealersTurn -> EndRound) with the classic variant's win resolver and
//! payout calculator. Behavioral quirks of the reference engine are
//! preserved deliberately -- the parity suite (beads-9ro.5) asserts
//! identical decisions, payouts, and card consumption, not idealized rules.

use crate::card::Rank;
use crate::counting::Counter;
use crate::hand::Hand;
use crate::rules::Rules;
use crate::settle::{self, LiveHand};
use crate::shoe::{DealSource, OutOfCards};
use crate::strategy::{Action, StrategyTable, ValidActions};

/// Deal one card, letting the decider observe it (every dealt card is
/// visible to a counting strategy in the reference engine, including
/// the dealer's hole card).
fn deal_card<S: DealSource, D: Decider>(shoe: &mut S, decider: &mut D) -> Result<Rank, OutOfCards> {
    let card = shoe.deal()?;
    decider.saw_card(card);
    Ok(card)
}

/// Which engine phase is asking for a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionPhase {
    /// The pre-peek early-surrender offer; the engine acts only on a
    /// Surrender answer and ignores anything else.
    EarlySurrender,
    /// The main per-hand play loop.
    Play,
}

/// Inversion-of-control seam for everything the round flow asks an
/// outside party: bets, insurance, and play decisions, plus card
/// visibility (counting) and the between-rounds reshuffle hook. The
/// batch entry points use `TableDecider` (strategy chart + optional
/// Hi-Lo counter); interactive sessions use a channel-backed decider
/// that blocks on the user (session.rs). One round implementation
/// serves both -- that is the point: there is no second state machine
/// to drift.
pub trait Decider {
    /// Observe a dealt card (counting); default: ignore.
    fn saw_card(&mut self, _card: Rank) {}

    /// The bet `seat` places this round.
    fn bet(&mut self, seat: usize, rules: &Rules, money: f64) -> f64;

    /// Whether `seat` takes insurance against a dealer ace.
    fn wants_insurance(&mut self, seat: usize, players: &[PlayerRound], dealer_up: Rank) -> bool;

    /// Choose an action for `players[seat].hands[hand_index]`.
    fn decide(
        &mut self,
        seat: usize,
        hand_index: usize,
        phase: DecisionPhase,
        players: &[PlayerRound],
        dealer_up: Rank,
        valid: &ValidActions,
    ) -> Action;

    /// Between-rounds hook (reshuffle detection for the counter).
    fn finish_round(&mut self, _remaining_before: usize, _remaining_after: usize) {}

    /// Observe the final balances after all wagers have settled.
    fn settled(&mut self, _players: &[PlayerRound]) {}
}

#[derive(Clone, Copy)]
pub(crate) struct MartingaleConfig {
    pub initial_bet: f64,
    pub max_bet_override: Option<f64>,
}

struct Martingale {
    config: MartingaleConfig,
    next_bets: Vec<f64>,
    table_max: f64,
}

/// The batch decider: strategy chart lookups, optionally with Hi-Lo
/// counting (bet ramp, Illustrious 18 deviations, TC insurance) and the
/// always-insure test hook. Monomorphized into the round flow, this
/// compiles to the same decisions the pre-trait code made inline.
pub struct TableDecider<'a> {
    table: &'a StrategyTable,
    counter: Option<Counter>,
    always_insure: bool,
    martingale: Option<Martingale>,
}

impl<'a> TableDecider<'a> {
    pub fn new(table: &'a StrategyTable, counter: Option<Counter>, always_insure: bool) -> Self {
        TableDecider {
            table,
            counter,
            always_insure,
            martingale: None,
        }
    }

    pub(crate) fn with_martingale(
        mut self,
        config: MartingaleConfig,
        seats: usize,
        table_max: f64,
    ) -> Self {
        self.martingale = Some(Martingale {
            config,
            next_bets: vec![config.initial_bet; seats],
            table_max,
        });
        self
    }
}

impl Decider for TableDecider<'_> {
    fn saw_card(&mut self, card: Rank) {
        if let Some(c) = self.counter.as_mut() {
            c.saw_card(card);
        }
    }

    fn bet(&mut self, seat: usize, rules: &Rules, money: f64) -> f64 {
        if let Some(martingale) = &self.martingale {
            let cap = martingale.config.max_bet_override.unwrap_or(rules.max_bet);
            return martingale.next_bets[seat]
                .min(cap)
                .min(rules.max_bet)
                .min(money)
                .max(rules.min_bet);
        }
        match self.counter.as_ref() {
            Some(c) => c.bet_amount(rules.min_bet, rules.max_bet, money),
            None => rules.min_bet,
        }
    }

    fn wants_insurance(
        &mut self,
        _seat: usize,
        _players: &[PlayerRound],
        _dealer_up: Rank,
    ) -> bool {
        match self.counter.as_ref() {
            Some(c) => c.wants_insurance(),
            None => self.always_insure,
        }
    }

    fn decide(
        &mut self,
        seat: usize,
        hand_index: usize,
        _phase: DecisionPhase,
        players: &[PlayerRound],
        dealer_up: Rank,
        valid: &ValidActions,
    ) -> Action {
        let hand = &players[seat].hands[hand_index];
        // Counting deviations first (which fold pending cards into the
        // count), then the strategy chart.
        if let Some(c) = self.counter.as_mut()
            && let Some(action) = c.decide_deviation(hand, dealer_up)
        {
            return action;
        }
        if let Some(martingale) = &self.martingale
            && valid.double
            && 2.0 * players[seat].bets[hand_index] > martingale.table_max
        {
            let valid = ValidActions {
                double: false,
                ..*valid
            };
            return self.table.decide(hand, dealer_up, &valid);
        }
        self.table.decide(hand, dealer_up, valid)
    }

    fn settled(&mut self, players: &[PlayerRound]) {
        if let Some(martingale) = self.martingale.as_mut() {
            for (next_bet, player) in martingale.next_bets.iter_mut().zip(players) {
                if player.initial_bets == 0.0 {
                    continue;
                }
                let net = player.net();
                if net > 0.0 {
                    *next_bet = martingale.config.initial_bet;
                } else if net < 0.0 {
                    *next_bet = 2.0 * player.initial_bets;
                }
            }
        }
    }

    fn finish_round(&mut self, remaining_before: usize, remaining_after: usize) {
        if let Some(c) = self.counter.as_mut() {
            c.finish_round(remaining_before, remaining_after);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Winner {
    Player,
    Dealer,
    Draw,
}

impl Winner {
    pub fn as_str(self) -> &'static str {
        match self {
            Winner::Player => "player",
            Winner::Dealer => "dealer",
            Winner::Draw => "draw",
        }
    }
}

/// Per-player state for one round. Mirrors the round-relevant fields of
/// `cardsharp.blackjack.actor.Player` (which the Python engine rebuilds
/// from scratch every round).
#[derive(Debug, Clone)]
pub struct PlayerRound {
    pub money: f64,
    pub initial_bankroll: f64,
    pub hands: Vec<Hand>,
    pub bets: Vec<f64>,
    pub original_bets: Vec<f64>,
    pub hand_done: Vec<bool>,
    pub action_history: Vec<Vec<Action>>,
    pub insurance: f64,
    pub total_bets: f64,
    pub initial_bets: f64,
    pub total_winnings: f64,
    pub blackjack: bool,
    pub winners: Vec<Winner>,
}

impl PlayerRound {
    pub fn new(initial_bankroll: f64) -> Self {
        PlayerRound {
            money: initial_bankroll,
            initial_bankroll,
            hands: vec![Hand::new()],
            bets: Vec::new(),
            original_bets: Vec::new(),
            hand_done: vec![false],
            action_history: vec![Vec::new()],
            insurance: 0.0,
            total_bets: 0.0,
            initial_bets: 0.0,
            total_winnings: 0.0,
            blackjack: false,
            winners: Vec::new(),
        }
    }

    pub fn net(&self) -> f64 {
        self.money - self.initial_bankroll
    }

    fn can_afford(&self, amount: f64) -> bool {
        self.money >= amount
    }

    fn is_done(&self) -> bool {
        self.hand_done.iter().all(|d| *d)
    }

    fn place_bet(&mut self, amount: f64) {
        self.money -= amount;
        self.bets = vec![amount];
        self.original_bets = vec![amount];
        self.total_bets += amount;
        self.initial_bets += amount;
    }

    fn buy_insurance(&mut self, amount: f64) {
        self.insurance = amount;
        self.money -= amount;
        self.total_bets += amount;
    }

    /// Mirrors `Player.payout`: pays `amount` to the player and closes the
    /// bet on that hand.
    fn payout(&mut self, hand_index: usize, amount: f64) {
        let bet = self.bets[hand_index];
        self.money += amount;
        self.total_winnings += amount - bet;
        self.bets[hand_index] = 0.0;
    }

    fn payout_insurance(&mut self, amount: f64) {
        self.money += amount;
        self.total_winnings += amount - self.insurance;
        self.insurance = 0.0;
    }

    /// Busting ends this hand.
    fn hit(&mut self, hand_index: usize, card: Rank) {
        self.hands[hand_index].add(card);
        if self.hands[hand_index].value() > 21 {
            self.hand_done[hand_index] = true;
        }
    }

    /// Mirrors `Player.surrender`: half the bet comes back, the hand closes.
    fn surrender(&mut self, hand_index: usize) {
        let bet = self.bets[hand_index];
        let refund = bet / 2.0;
        self.money += refund;
        self.total_winnings -= bet - refund;
        self.bets[hand_index] = 0.0;
        self.hand_done[hand_index] = true;
    }

    fn double_down(&mut self, hand_index: usize) {
        let bet = self.bets[hand_index];
        self.money -= bet;
        self.total_bets += bet;
        self.bets[hand_index] *= 2.0;
    }

    /// Mirrors `Player.split`: moves the second card into a new hand and
    /// posts a matching bet. The dealt replacement cards are the caller's
    /// job (as in `PlayersTurnState.player_action`).
    fn split(&mut self, hand_index: usize) {
        let bet = self.bets[hand_index];

        self.money -= bet;
        self.total_bets += bet;

        let moved = self.hands[hand_index]
            .pop()
            .expect("split requires a two-card hand");
        let mut new_hand = Hand::new();
        new_hand.mark_split();
        new_hand.add(moved);
        self.hands[hand_index].mark_split();

        self.hands.push(new_hand);
        self.hand_done.push(false);
        self.bets.push(bet);
        self.original_bets.push(bet);
        self.action_history.push(Vec::new());
    }
}

pub struct RoundConfig {
    /// Starting bankroll applied by batch callers when constructing each seat.
    /// `play_round` uses the balances of its supplied players.
    pub initial_bankroll: f64,
    /// Rao-Blackwellized settlement: record the exact expected net over
    /// the dealer's draw distribution instead of the realized net. The
    /// dealer still draws physically. With unsupported rules or a source
    /// that recycles cards before exhaustion, record the realized net.
    pub conditional_settlement: bool,
}

pub struct RoundResult {
    pub players: Vec<PlayerRound>,
    pub dealer: Hand,
    /// The Rao-Blackwellized round net, when conditional settlement is
    /// on, or the realized net when a conditional estimate is unavailable.
    pub conditional_net: Option<f64>,
    /// Each player's first two cards as dealt, before any split or hit
    /// reshapes the hands. With the dealer upcard this is the round's
    /// deal state -- the key the per-deal EV diagnostic buckets by.
    pub first_cards: Vec<(Rank, Rank)>,
}

/// Play one full round. The shoe's `begin_round`/`end_round` bracketing
/// matches `DealingState.deal` and `EndRoundState.handle`. The caller
/// builds the seats (so sessions can persist per-seat bankrolls); the
/// decider answers every bet, insurance, and play question -- a
/// `TableDecider` reproduces the reference engine's strategy-driven
/// rounds exactly.
pub fn play_round<S: DealSource, D: Decider>(
    shoe: &mut S,
    rules: &Rules,
    cfg: &RoundConfig,
    decider: &mut D,
    mut players: Vec<PlayerRound>,
) -> Result<RoundResult, OutOfCards> {
    // PlacingBetsState: the decider's bet -- table minimum for flat
    // betting, the true-count ramp when counting, the user's wager in a
    // session. A counting decider uses the round-start count (cards
    // dealt this round are not folded in until a play decision).
    for (seat, player) in players.iter_mut().enumerate() {
        let bet = decider.bet(seat, rules, player.money);
        player.place_bet(bet);
    }

    // DealingState: one card to each player then the dealer, twice. The
    // dealer's first card is the upcard.
    shoe.begin_round();
    let mut dealer = Hand::new();
    for _pass in 0..2 {
        for player in players.iter_mut() {
            let card = deal_card(shoe, decider)?;
            player.hands[0].add(card);
        }
        dealer.add(deal_card(shoe, decider)?);
    }

    let first_cards: Vec<(Rank, Rank)> = players
        .iter()
        .map(|p| {
            let ranks = p.hands[0].ranks();
            (ranks[0], ranks[1])
        })
        .collect();

    // DealingState.check_blackjack: in no-peek mode, naturals are flagged
    // so they stand automatically; resolution waits for EndRound.
    if !rules.dealer_peek {
        for player in &mut players {
            if player.hands[0].is_blackjack() {
                player.blackjack = true;
                player.hand_done[0] = true;
            }
        }
    }

    let dealer_up = dealer.ranks()[0];
    let mut round_over = false;

    // OfferInsuranceState, in handler order: insurance offers, early
    // surrender, peek (dealer blackjack / insurance loss / natural payout).
    // Counting insures at TC >= 3 using the round-start count (the
    // reference's decide_insurance never folds in this round's cards).
    // Each seat is asked individually; the batch decider answers the
    // same for every seat, preserving the old single-question semantics.
    offer_insurance(&mut players, dealer_up, rules, decider);

    if rules.allow_early_surrender {
        early_surrender_phase(&mut players, dealer_up, rules, decider);
    }

    if rules.dealer_peek {
        if (dealer_up == Rank::Ace || dealer_up.bj_value() == 10) && dealer.is_blackjack() {
            handle_dealer_blackjack(&mut players, rules);
            round_over = true;
        }
        if !round_over {
            // Peek confirmed no dealer blackjack: outstanding insurance is
            // lost, and player naturals are paid immediately.
            for player in &mut players {
                if player.insurance > 0.0 {
                    player.insurance = 0.0;
                }
            }
            for player in &mut players {
                if player.hands[0].is_blackjack() {
                    let bet = player.bets[0];
                    let amount = bet + bet * rules.blackjack_payout;
                    player.payout(0, amount);
                    player.blackjack = true;
                    player.hand_done[0] = true;
                }
            }
        }
    }

    let mut conditional_payout_net: Option<f64> = None;
    if !round_over {
        players_turn(&mut players, dealer_up, shoe, rules, decider)?;
        if cfg.conditional_settlement
            && rules.should_dealer_hit(&dealer)
            && rules.supports_conditional_settlement()
            && shoe.draws_without_replacement()
        {
            conditional_payout_net = conditional_round_net(&players, &dealer, shoe, rules);
        }
        dealers_turn(&players, &mut dealer, shoe, rules, decider)?;
    }

    // EndRoundState.
    calculate_winner(&mut players, &dealer, rules);
    resolve_no_peek_insurance(&mut players, &dealer, rules);
    handle_payouts(&mut players, &dealer, rules);

    shoe.end_round();
    decider.settled(&players);

    // Use the realized net when the conditional distribution is unavailable
    // or when no unsettled payout depends on the dealer's draws.
    let conditional_net = if cfg.conditional_settlement {
        let realized: f64 = players.iter().map(|p| p.net()).sum();
        Some(conditional_payout_net.unwrap_or(realized))
    } else {
        None
    };

    Ok(RoundResult {
        players,
        dealer,
        conditional_net,
        first_cards,
    })
}

fn offer_insurance<D: Decider>(
    players: &mut [PlayerRound],
    dealer_up: Rank,
    rules: &Rules,
    decider: &mut D,
) {
    if dealer_up == Rank::Ace && rules.allow_insurance {
        for seat in 0..players.len() {
            let insurance_bet = players[seat].bets[0] / 2.0;
            if players[seat].can_afford(insurance_bet)
                && decider.wants_insurance(seat, players, dealer_up)
            {
                players[seat].buy_insurance(insurance_bet);
            }
        }
    }
}

/// The Rao-Blackwellized round net: the players' current net (stakes
/// already posted, dealer-independent payouts already made) plus the
/// expected payout of every live hand over the dealer's draw distribution.
/// Returns None when nothing depends on the dealer or the shoe cannot
/// support the recursion.
fn conditional_round_net<S: DealSource>(
    players: &[PlayerRound],
    dealer: &Hand,
    shoe: &S,
    rules: &Rules,
) -> Option<f64> {
    let mut live = Vec::new();
    let mut fixed_payout = 0.0;
    for player in players {
        for (i, hand) in player.hands.iter().enumerate() {
            if i < player.bets.len() && player.bets[i] <= 0.0 {
                continue;
            }
            if hand.is_empty() || hand.value() > 21 || hand.is_blackjack() {
                continue;
            }
            if rules.is_five_card_charlie(hand) && !dealer.is_blackjack() {
                fixed_payout += 2.0 * player.bets[i];
                continue;
            }
            live.push(LiveHand {
                value: hand.value(),
                bet: player.bets[i],
            });
        }
    }
    if live.is_empty() {
        return None;
    }

    let n_remaining = shoe.cards_remaining() as u32;
    if n_remaining == 0 {
        return None; // mid-round exhaustion edge: settle on realized cards
    }
    let counts = shoe.remaining_rank_counts();
    let expected_payout = settle::try_expected_payout(
        dealer.value(),
        dealer.is_soft(),
        &counts,
        n_remaining,
        rules,
        &live,
    )?;

    // Subtract each starting bankroll before summing, so a large balance
    // cannot round away another seat's much smaller gain or loss.
    let net_now: f64 = players.iter().map(PlayerRound::net).sum();
    Some(net_now + fixed_payout + expected_payout)
}

/// Early surrender offer, before the dealer peeks. The Python engine asks
/// the strategy through `Player.valid_actions` (the property variant, not
/// the state-machine variant) and acts only on a Surrender answer.
fn early_surrender_phase<D: Decider>(
    players: &mut [PlayerRound],
    dealer_up: Rank,
    rules: &Rules,
    decider: &mut D,
) {
    for seat in 0..players.len() {
        if players[seat].hand_done[0] || players[seat].hands[0].is_blackjack() {
            continue;
        }
        let valid = valid_actions_property(&players[seat], rules);
        let action = decider.decide(
            seat,
            0,
            DecisionPhase::EarlySurrender,
            players,
            dealer_up,
            &valid,
        );
        if action == Action::Surrender {
            players[seat].surrender(0);
        }
    }
}

/// Mirrors `OfferInsuranceState.handle_dealer_blackjack`.
fn handle_dealer_blackjack(players: &mut [PlayerRound], rules: &Rules) {
    for player in players.iter_mut() {
        if player.insurance > 0.0 {
            let total = player.insurance * (1.0 + rules.insurance_payout);
            player.payout_insurance(total);
        }
    }
    for player in players.iter_mut() {
        if player.hand_done[0] {
            continue; // already resolved (e.g. early surrender)
        }
        if player.hands[0].is_blackjack() {
            let bet = player.bets[0];
            player.payout(0, bet); // push
            player.winners = vec![Winner::Draw];
        } else {
            player.winners = vec![Winner::Dealer];
        }
        player.hand_done[0] = true;
    }
}

/// Mirrors `PlayersTurnState.get_valid_actions` under the classic action
/// validator.
fn valid_actions_state(player: &PlayerRound, hand_index: usize, rules: &Rules) -> ValidActions {
    let hand = &player.hands[hand_index];
    let has_doubled = player.action_history[hand_index].contains(&Action::Double);

    let is_split_ace = hand.is_split() && hand.ranks().first() == Some(&Rank::Ace);
    let mut valid = if is_split_ace && !rules.hit_split_aces {
        ValidActions::stand_only()
    } else {
        ValidActions::hit_stand()
    };
    if !has_doubled && hand.len() == 2 {
        if !is_split_ace
            && rules.can_double_down(hand)
            && player.can_afford(player.bets[hand_index])
        {
            valid.double = true;
        }
        if rules.can_split(hand)
            && rules.can_split_more(player.hands.len())
            && player.can_afford(player.bets[hand_index])
        {
            valid.split = true;
        }
        let is_first_action = player.action_history[hand_index].is_empty();
        if rules.can_surrender(hand, is_first_action) && !hand.is_split() {
            valid.surrender = true;
        }
    }
    valid
}

/// Mirrors the `Player.valid_actions` property, which the early-surrender
/// phase consults (it differs from the state-machine variant: no
/// affordability checks, a table-limit check on doubles, no split-ace
/// stand-only branch).
fn valid_actions_property(player: &PlayerRound, rules: &Rules) -> ValidActions {
    if player.hand_done[0] {
        return ValidActions::default();
    }
    let hand = &player.hands[0];
    match hand.len() {
        0 => return ValidActions::default(),
        1 => return ValidActions::hit_stand(),
        _ => {}
    }

    let mut valid = ValidActions::hit_stand();
    if hand.len() == 2 {
        if rules.can_double_down(hand) {
            let doubled_bet = player.bets[0] * 2.0;
            if doubled_bet <= rules.max_bet {
                valid.double = true;
            }
        }
        if hand.is_rank_pair()
            && rules.can_split(hand)
            && player.hands.len() < rules.max_splits as usize + 1
        {
            valid.split = true;
        }
        if !hand.is_split() {
            let is_first_action = player.action_history[0].is_empty();
            if rules.can_surrender(hand, is_first_action) {
                valid.surrender = true;
            }
        }
    }
    valid
}

/// Mirrors `PlayersTurnState.handle`: each hand is played to completion in
/// seat order; hands appended by splits are picked up by the growing index.
fn players_turn<S: DealSource, D: Decider>(
    players: &mut [PlayerRound],
    dealer_up: Rank,
    shoe: &mut S,
    rules: &Rules,
    decider: &mut D,
) -> Result<(), OutOfCards> {
    for seat in 0..players.len() {
        let mut hand_index = 0;
        while hand_index < players[seat].hands.len() {
            if players[seat].hand_done[hand_index] {
                hand_index += 1;
                continue;
            }
            while !players[seat].hand_done[hand_index] {
                let valid = valid_actions_state(&players[seat], hand_index, rules);
                if valid == ValidActions::stand_only() {
                    players[seat].hand_done[hand_index] = true;
                    break;
                }
                let action = decider.decide(
                    seat,
                    hand_index,
                    DecisionPhase::Play,
                    players,
                    dealer_up,
                    &valid,
                );
                if valid.contains(action) {
                    player_action(&mut players[seat], hand_index, action, shoe, rules, decider)?;
                } else {
                    // The reference engine forces a stand on an invalid
                    // action; unreachable with a well-formed table, kept
                    // for fidelity.
                    players[seat].hand_done[hand_index] = true;
                }
                let busted = players[seat].hands[hand_index].value() > 21;
                if busted || players[seat].is_done() {
                    break;
                }
            }
            hand_index += 1;
        }
    }
    Ok(())
}

/// Mirrors `PlayersTurnState.player_action`.
fn player_action<S: DealSource, D: Decider>(
    player: &mut PlayerRound,
    hand_index: usize,
    action: Action,
    shoe: &mut S,
    rules: &Rules,
    decider: &mut D,
) -> Result<(), OutOfCards> {
    player.action_history[hand_index].push(action);

    match action {
        Action::Hit => {
            let card = deal_card(shoe, decider)?;
            player.hit(hand_index, card);

            if rules.is_five_card_charlie(&player.hands[hand_index]) {
                player.hand_done[hand_index] = true;
            }
        }

        Action::Split => {
            player.split(hand_index);

            // One card to the original hand, then one to the new hand.
            let new_hand_index = player.hands.len() - 1;
            for i in [hand_index, new_hand_index] {
                let card = deal_card(shoe, decider)?;
                player.hands[i].add(card);
            }
        }

        Action::Double => {
            player.double_down(hand_index);
            let card = deal_card(shoe, decider)?;
            player.hit(hand_index, card);
            player.hand_done[hand_index] = true;
        }

        Action::Stand => {
            player.hand_done[hand_index] = true;
        }

        Action::Surrender => {
            player.surrender(hand_index);
            player.hand_done[hand_index] = true;
        }
    }
    Ok(())
}

/// Mirrors `DealersTurnState`: the dealer completes the hand only while at
/// least one player hand's outcome still depends on the dealer's total.
fn dealers_turn<S: DealSource, D: Decider>(
    players: &[PlayerRound],
    dealer: &mut Hand,
    shoe: &mut S,
    rules: &Rules,
    decider: &mut D,
) -> Result<(), OutOfCards> {
    if any_live_hand(players, rules) {
        while rules.should_dealer_hit(dealer) {
            dealer.add(deal_card(shoe, decider)?);
        }
    }
    Ok(())
}

fn any_live_hand(players: &[PlayerRound], rules: &Rules) -> bool {
    for player in players {
        for (i, hand) in player.hands.iter().enumerate() {
            if i < player.bets.len() && player.bets[i] <= 0.0 {
                continue; // surrendered, or already settled (e.g. paid BJ)
            }
            if hand.is_empty() {
                continue;
            }
            if hand.value() > 21 {
                continue; // busted: loses regardless of dealer total
            }
            if hand.is_blackjack() || rules.is_five_card_charlie(hand) {
                continue; // outcome fixed by the dealt dealer cards
            }
            return true;
        }
    }
    false
}

/// Mirrors `EndRoundState.calculate_winner` with `ClassicWinResolver`.
/// The branch chain transliterates the resolver clause-for-clause, so
/// same-bodied arms are intentional.
#[allow(clippy::if_same_then_else)]
fn calculate_winner(players: &mut [PlayerRound], dealer: &Hand, rules: &Rules) {
    let dealer_value = dealer.value();
    let dealer_blackjack = dealer.is_blackjack();

    for player in players {
        player.winners.clear();
        for hand in &player.hands {
            let player_value = hand.value();
            let player_blackjack = hand.is_blackjack();
            let winner = if player_blackjack && dealer_blackjack {
                Winner::Draw
            } else if player_blackjack {
                Winner::Player
            } else if dealer_blackjack {
                Winner::Dealer
            } else if rules.is_five_card_charlie(hand) {
                Winner::Player
            } else if player_value > 21 {
                Winner::Dealer
            } else if dealer_value > 21 {
                Winner::Player
            } else if player_value > dealer_value {
                Winner::Player
            } else if dealer_value > player_value {
                Winner::Dealer
            } else {
                Winner::Draw
            };
            player.winners.push(winner);
        }
    }
}

/// Mirrors `EndRoundState.resolve_no_peek_insurance`.
fn resolve_no_peek_insurance(players: &mut [PlayerRound], dealer: &Hand, rules: &Rules) {
    if rules.dealer_peek {
        return;
    }
    let dealer_blackjack = dealer.is_blackjack();
    for player in players {
        if player.insurance <= 0.0 {
            continue;
        }
        if dealer_blackjack {
            let payout = player.insurance * (1.0 + rules.insurance_payout);
            player.payout_insurance(payout);
        }
        player.insurance = 0.0;
    }
}

/// Mirrors `EndRoundState.handle_payouts` on the classic-variant path
/// (payout calculator present, so the bonus-combination branch is dead).
fn handle_payouts(players: &mut [PlayerRound], dealer: &Hand, rules: &Rules) {
    let dealer_blackjack = dealer.is_blackjack();
    let is_no_peek = !rules.dealer_peek;

    for player in players {
        // Void late surrenders against a revealed dealer blackjack in
        // no-peek mode (early surrender, decided before the dealer checks,
        // holds).
        if is_no_peek && dealer_blackjack && !rules.allow_early_surrender {
            for i in 0..player.hands.len() {
                if player.bets[i] == 0.0
                    && i < player.original_bets.len()
                    && player.original_bets[i] > 0.0
                {
                    let original = player.original_bets[i];
                    let half = original / 2.0;
                    player.money -= half;
                    player.total_winnings -= half;
                    player.bets[i] = original;
                    player.winners[i] = Winner::Dealer;
                }
            }
        }

        for i in 0..player.hands.len() {
            let bet = player.bets[i];
            if bet == 0.0 {
                continue;
            }
            let is_blackjack = player.blackjack && !player.hands[i].is_split();
            match player.winners[i] {
                Winner::Player => {
                    let amount = if is_blackjack {
                        bet * (1.0 + rules.blackjack_payout)
                    } else {
                        bet * 2.0
                    };
                    player.payout(i, amount);
                }
                Winner::Draw => {
                    player.payout(i, bet);
                }
                Winner::Dealer => {}
            }
        }

        // OBO (Original Bets Only): with a no-peek dealer blackjack the
        // player's exposure is capped at the initial wager.
        if is_no_peek && dealer_blackjack && rules.allow_obo {
            let losing_total: f64 = (0..player.hands.len())
                .filter(|i| player.winners[*i] == Winner::Dealer)
                .map(|i| player.bets[i])
                .sum();
            if losing_total > player.initial_bets {
                let refund = losing_total - player.initial_bets;
                player.money += refund;
            }
        }
    }
}

#[cfg(kani)]
mod verification {
    use super::*;
    use crate::shoe::CardStream;

    struct InsuranceReply {
        take: bool,
        asked: bool,
    }

    impl Decider for InsuranceReply {
        fn bet(&mut self, _: usize, _: &Rules, _: f64) -> f64 {
            unreachable!("the opening wager is already posted")
        }

        fn wants_insurance(&mut self, _: usize, _: &[PlayerRound], _: Rank) -> bool {
            assert!(
                !self.asked,
                "a seat should receive only one insurance offer"
            );
            self.asked = true;
            self.take
        }

        fn decide(
            &mut self,
            _: usize,
            _: usize,
            _: DecisionPhase,
            _: &[PlayerRound],
            _: Rank,
            _: &ValidActions,
        ) -> Action {
            unreachable!("the harness selects the play action")
        }
    }

    fn seat_with_wager() -> (PlayerRound, f64, f64) {
        let balance = f64::from_bits(kani::any());
        let stake = f64::from_bits(kani::any());
        kani::assume(balance.is_finite() && balance >= 0.0);
        kani::assume(stake.is_finite() && stake > 0.0);

        // Model a seat after it has posted the opening wager.
        let mut seat = PlayerRound::new(balance);
        seat.bets.push(stake);
        seat.original_bets.push(stake);
        (seat, balance, stake)
    }

    fn symbolic_rank() -> Rank {
        let code = kani::any::<u8>();
        kani::assume((1..=13).contains(&code));
        Rank::from_code(code).unwrap()
    }

    // From this crate: cargo kani --harness affordability
    #[kani::proof]
    #[kani::unwind(5)]
    fn double_and_split_affordability() {
        let (mut seat, balance, stake) = seat_with_wager();
        let first = symbolic_rank();
        let second = symbolic_rank();
        seat.hands[0].add(first);
        seat.hands[0].add(second);
        let rules = Rules {
            allow_double_down: kani::any(),
            allow_split: kani::any(),
            ..Rules::default()
        };
        let valid = valid_actions_state(&seat, 0, &rules);
        assert_eq!(valid.double, rules.allow_double_down && balance >= stake);
        assert_eq!(
            valid.split,
            rules.allow_split && first == second && balance >= stake
        );

        let action = if kani::any() {
            Action::Double
        } else {
            Action::Split
        };
        kani::cover!(balance == stake && valid.double && action == Action::Double);
        kani::cover!(balance == stake && valid.split && action == Action::Split);
        kani::cover!(balance < stake && !valid.double && !valid.split);

        if valid.contains(action) {
            let mut cards = CardStream::new(vec![Rank::Two, Rank::Three]);
            let mut decider = InsuranceReply {
                take: false,
                asked: false,
            };
            assert!(player_action(&mut seat, 0, action, &mut cards, &rules, &mut decider).is_ok());
            assert_eq!(seat.money, balance - stake);
            assert!(seat.money.is_finite() && seat.money >= 0.0);
            if balance == stake {
                assert_eq!(seat.money, 0.0);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn insurance_then_play_affordability() {
        let (mut seat, balance, stake) = seat_with_wager();
        // A pair makes both follow-up actions legal whenever funds permit.
        seat.hands[0].add(Rank::Eight);
        seat.hands[0].add(Rank::Eight);
        let mut players = [seat];
        let rules = Rules {
            allow_insurance: kani::any(),
            ..Rules::default()
        };
        let dealer_up = symbolic_rank();
        let take = kani::any();
        let mut decider = InsuranceReply { take, asked: false };

        offer_insurance(&mut players, dealer_up, &rules, &mut decider);

        let cost = stake / 2.0;
        let offered = rules.allow_insurance && dealer_up == Rank::Ace && balance >= cost;
        let bought = offered && take;
        let remaining = if bought { balance - cost } else { balance };
        let seat = &players[0];
        assert_eq!(decider.asked, offered);
        assert_eq!(seat.insurance, if bought { cost } else { 0.0 });
        assert_eq!(seat.money, remaining);
        assert!(seat.money.is_finite() && seat.money >= 0.0);
        if bought && balance == cost {
            assert_eq!(seat.money, 0.0);
        }

        let valid = valid_actions_state(seat, 0, &rules);
        assert_eq!(valid.double, remaining >= stake);
        assert_eq!(valid.split, remaining >= stake);
        kani::cover!(bought && cost > 0.0 && balance == cost);
        kani::cover!(
            rules.allow_insurance && dealer_up == Rank::Ace && balance < cost && !decider.asked
        );
        kani::cover!(offered && !take);
        kani::cover!(bought && balance >= stake && !valid.double && !valid.split);
    }

    const NATURAL: u8 = 23;
    const CHARLIE: u8 = 22;

    fn hand_with_cards(ranks: &[Rank]) -> Hand {
        let mut hand = Hand::new();
        for &rank in ranks {
            hand.add(rank);
        }
        hand
    }

    fn two_card_hand(first: Rank, second: Rank, split: bool) -> (Hand, u8) {
        let mut hand = hand_with_cards(&[first, second]);
        if split {
            hand.mark_split();
        }
        // With two cards, an ace can always be counted as eleven. Rank codes
        // are their point values with faces capped at ten and aces at one.
        let base = first.code().min(10) + second.code().min(10);
        let total = base
            + if first == Rank::Ace || second == Rank::Ace {
                10
            } else {
                0
            };
        let strength = if total == 21 && !split {
            NATURAL
        } else {
            total
        };
        (hand, strength)
    }

    fn assert_settlement(
        (player_hand, player_strength): (Hand, u8),
        (dealer, dealer_strength): (Hand, u8),
        rules: &Rules,
    ) -> (Winner, f64) {
        let mut player = PlayerRound::new(100.0);
        player.place_bet(10.0);
        // No-peek play records the natural flag from the dealt player hand.
        player.blackjack = player_hand.is_blackjack();
        player.hands[0] = player_hand;
        let mut players = [player];
        calculate_winner(&mut players, &dealer, rules);
        handle_payouts(&mut players, &dealer, rules);

        let (expected_winner, expected_return) = match player_strength.cmp(&dealer_strength) {
            std::cmp::Ordering::Greater if player_strength == NATURAL => (Winner::Player, 25.0),
            std::cmp::Ordering::Greater => (Winner::Player, 20.0),
            std::cmp::Ordering::Equal => (Winner::Draw, 10.0),
            std::cmp::Ordering::Less => (Winner::Dealer, 0.0),
        };
        let seat = &players[0];
        let gross_return = seat.money - 90.0;
        assert_eq!(seat.winners.as_slice(), &[expected_winner]);
        assert_eq!(gross_return, expected_return);
        (seat.winners[0], gross_return)
    }

    // From this crate: cargo kani --harness settlement
    #[kani::proof]
    #[kani::unwind(8)]
    fn two_card_settlement() {
        let split = kani::any();
        let player = two_card_hand(symbolic_rank(), symbolic_rank(), split);
        let dealer = two_card_hand(symbolic_rank(), symbolic_rank(), false);
        let player_strength = player.1;
        let dealer_strength = dealer.1;
        let (winner, gross_return) = assert_settlement(player, dealer, &Rules::default());

        kani::cover!(!split && player_strength == NATURAL && gross_return == 25.0);
        kani::cover!(split && player_strength == 21 && gross_return == 20.0);
        kani::cover!(player_strength == 20 && dealer_strength == 20 && winner == Winner::Draw);
        kani::cover!(
            player_strength == NATURAL && dealer_strength == NATURAL && gross_return == 10.0
        );
        kani::cover!(
            split && player_strength == 21 && dealer_strength == NATURAL && gross_return == 0.0
        );
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn multi_card_settlement() {
        use Rank::{Ace, Five, Four, Six, Ten, Three, Two};

        let player_case = kani::any::<u8>();
        let dealer_case = kani::any::<u8>();
        kani::assume(player_case < 6 && dealer_case < 4);
        let charlie_enabled = kani::any();
        let rules = Rules {
            five_card_charlie: charlie_enabled,
            ..Rules::default()
        };

        // Strength compares ordinary totals directly, ranks naturals and
        // Charlies above 21, and treats two busted hands as a dealer win.
        let player = match player_case {
            0 => (
                hand_with_cards(&[Two; 5]),
                if charlie_enabled { CHARLIE } else { 10 },
            ),
            1 => (hand_with_cards(&[Ten, Five, Two, Two, Three]), 0),
            2 => (hand_with_cards(&[Ten, Six, Five]), 21),
            3 => (hand_with_cards(&[Ten, Four, Four]), 18),
            4 => two_card_hand(Ten, Ace, false),
            _ => two_card_hand(Ten, Ace, true),
        };
        let dealer = match dealer_case {
            0 => (hand_with_cards(&[Ten, Ten]), 20),
            1 => (hand_with_cards(&[Ace, Ten]), NATURAL),
            2 => (hand_with_cards(&[Ten, Six, Five]), 21),
            _ => (hand_with_cards(&[Ten, Six, Ten]), 1),
        };
        let (winner, gross_return) = assert_settlement(player, dealer, &rules);
        kani::cover!(
            charlie_enabled && player_case == 0 && dealer_case == 0 && gross_return == 20.0
        );
        kani::cover!(
            charlie_enabled && player_case == 0 && dealer_case == 1 && gross_return == 0.0
        );
        kani::cover!(
            !charlie_enabled && player_case == 0 && dealer_case == 0 && gross_return == 0.0
        );
        kani::cover!(
            charlie_enabled && player_case == 1 && dealer_case == 3 && winner == Winner::Dealer
        );
        kani::cover!(player_case == 2 && dealer_case == 2 && gross_return == 10.0);
        kani::cover!(player_case == 3 && dealer_case == 3 && gross_return == 20.0);
        kani::cover!(player_case == 4 && dealer_case == 2 && gross_return == 25.0);
        kani::cover!(player_case == 5 && dealer_case == 2 && gross_return == 10.0);
    }

    // From this crate: cargo kani --harness no_peek_obo_refund
    #[kani::proof]
    #[kani::unwind(5)]
    fn no_peek_obo_refund() {
        use Rank::{Ace, Eight, Five, Ten};

        let allow_obo = kani::any();
        let rules = Rules {
            dealer_peek: false,
            allow_obo,
            allow_double_after_split: true,
            ..Rules::default()
        };
        let doubled_hand = usize::from(kani::any::<bool>());
        let busts = [kani::any::<bool>(), kani::any::<bool>()];
        let mut left = hand_with_cards(&[Eight, Eight, if busts[0] { Ten } else { Five }]);
        let mut right = hand_with_cards(&[Eight, Eight, if busts[1] { Ten } else { Five }]);
        left.mark_split();
        right.mark_split();
        let (left_bet, right_bet) = if doubled_hand == 0 {
            (20.0, 10.0)
        } else {
            (10.0, 20.0)
        };
        // One initial stake plus two additional stakes have already been debited.
        let seat = PlayerRound {
            money: 70.0,
            initial_bets: 10.0,
            total_bets: 30.0,
            hands: vec![left, right],
            bets: vec![left_bet, right_bet],
            original_bets: vec![10.0, 10.0],
            hand_done: vec![true, true],
            ..PlayerRound::new(100.0)
        };
        let dealer = hand_with_cards(&[Ace, Ten]);
        let mut players = [seat];
        calculate_winner(&mut players, &dealer, &rules);
        handle_payouts(&mut players, &dealer, &rules);
        let seat = &players[0];
        assert_eq!(seat.winners.as_slice(), &[Winner::Dealer, Winner::Dealer]);
        assert_eq!(seat.money - 70.0, if allow_obo { 20.0 } else { 0.0 });
        assert_eq!(seat.net(), if allow_obo { -10.0 } else { -30.0 });

        kani::cover!(allow_obo && doubled_hand == 0 && busts == [true, false]);
        kani::cover!(allow_obo && doubled_hand == 1 && busts == [false, true]);
        kani::cover!(allow_obo && busts == [true, true]);
        kani::cover!(allow_obo && busts == [false, false]);
        kani::cover!(!allow_obo && doubled_hand == 0);
        kani::cover!(!allow_obo && doubled_hand == 1);
    }
}
