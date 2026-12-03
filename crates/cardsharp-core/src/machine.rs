//! The resumable round state machine (beads-i2s.1, natively).
//!
//! [`RoundMachine`] is the interactive counterpart of the batch runner:
//! `step(answer)` runs the engine forward to its next question and hands
//! it back. It is plain Rust -- `Send`, no PyO3, no threads -- so a Rust
//! caller drives a table directly, and [`crate::session::Session`] is a
//! thin PyO3 wrapper over it.
//!
//! ```no_run
//! use cardsharp_core::machine::{Answer, RoundMachine, Source, Step};
//! use cardsharp_core::rules::Rules;
//! use cardsharp_core::strategy::Action;
//!
//! let mut table = RoundMachine::new(Rules::default(), Source::shoe(&Rules::default(), "perfect", None, 7).unwrap(), vec![1000.0]);
//! let mut step = table.step(Answer::Bets(vec![10.0])).unwrap();
//! while let Step::Ask(ask) = &step {
//!     let answer = if ask.valid.stand { Answer::Action(Action::Stand) } else { Answer::Insurance(false) };
//!     step = table.step(answer).unwrap();
//! }
//! ```
//!
//! # How control is inverted, and why not with a thread
//!
//! There is exactly ONE round implementation -- [`play_round`] -- and it
//! drives the conversation: it calls the [`Decider`] whenever it needs an
//! answer. Turning that inside out, so the CALLER drives, needs some way
//! to suspend a Rust call stack, and Rust has none on stable.
//!
//! The predecessor of this module borrowed a thread for it: `play_round`
//! ran on a worker whose decider blocked on a channel, and the Python side
//! released the GIL and waited. That works, but it costs a thread and two
//! channels per open session and only ever existed to cross the GIL.
//!
//! This machine replays instead. It keeps the shoe as it stood at the
//! START of the round plus the answers given so far, and every `step`
//! plays the round again from that point: answers 0..n come from the log,
//! and the FIRST question past the log is recorded and handed back. The
//! engine is then answered "stand" (or "decline") so it unwinds, and
//! everything from that point on -- including the shoe clone and any
//! error -- is thrown away. The shoe is committed only when a replay
//! reaches the end of the round without asking anything new, which is
//! exactly when every answer used was a real one.
//!
//! So the round is played O(k) times for k decisions instead of once.
//! That is the price, and it is the right one here: k is a handful (a
//! busy round is a dozen), each replay is microseconds, and the
//! alternative -- a second, incremental implementation of the round flow
//! -- is the one thing this crate has consistently refused to have, since
//! two implementations drift and the parity corpus can only pin one.
//!
//! Speculation cannot leak. The scratch shoe is a clone, the seats are
//! rebuilt from the persistent bankrolls each time, and the decider is
//! fresh, so a discarded replay leaves nothing behind.

use crate::card::Rank;
use crate::round::{Decider, DecisionPhase, PlayerRound, RoundConfig, play_round};
use crate::rules::Rules;
use crate::shoe::{CardStream, DealSource, OutOfCards, Shoe, ShoeOptions, ShuffleStyle};
use crate::sim::{RoundRecord, make_record};
use crate::strategy::{Action, ValidActions};
use rand::SeedableRng;
use rand_xoshiro::Xoshiro256PlusPlus;
use std::fmt;

/// One seat's view of the table mid-round, snapshotted at every decision
/// point. Carries everything the event-translation layer needs to render
/// or emit per-card events by diffing consecutive snapshots.
#[cfg_attr(feature = "python", pyo3::pyclass(get_all))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub struct SeatSnapshot {
    /// Hands as rank codes (Ace=1 .. King=13), in play order.
    pub hands: Vec<Vec<u32>>,
    /// Actions resolved so far, per hand.
    pub actions: Vec<Vec<String>>,
    /// Per-hand bets as they currently stand.
    pub bets: Vec<f64>,
    pub hand_done: Vec<bool>,
    pub insurance: f64,
    pub money: f64,
}

fn snapshot_players(players: &[PlayerRound]) -> Vec<SeatSnapshot> {
    players
        .iter()
        .map(|p| SeatSnapshot {
            hands: p
                .hands
                .iter()
                .map(|h| h.ranks().iter().map(|r| r.code() as u32).collect())
                .collect(),
            actions: p
                .action_history
                .iter()
                .map(|hist| hist.iter().map(|a| a.as_str().to_string()).collect())
                .collect(),
            bets: p.bets.clone(),
            hand_done: p.hand_done.clone(),
            insurance: p.insurance,
            money: p.money,
        })
        .collect()
}

/// What the engine is waiting for.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskKind {
    /// Insurance against a dealer ace. Answer with [`Answer::Insurance`].
    Insurance,
    /// The pre-peek early-surrender offer. Answer with an
    /// [`Answer::Action`]; the engine acts only on `Surrender` and treats
    /// anything else as declining.
    EarlySurrender,
    /// The main per-hand play loop. Answer with an [`Answer::Action`] the
    /// ask's `valid` set contains.
    Play,
}

/// A question the engine stopped on.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub struct Ask {
    pub kind: AskKind,
    /// Seat being asked.
    pub seat: usize,
    /// Hand being asked about (always 0 for insurance and early
    /// surrender, which precede any split).
    pub hand_index: usize,
    /// Legal actions. Empty for [`AskKind::Insurance`], which takes a
    /// yes/no rather than an action.
    pub valid: ValidActions,
    /// Every seat's state at this moment.
    pub players: Vec<SeatSnapshot>,
    /// The dealer's upcard. The hole card is never visible here.
    pub dealer_up: Rank,
}

/// A completed round.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub struct Finished {
    pub record: RoundRecord,
    /// Per-seat bankrolls after settlement.
    pub money: Vec<f64>,
}

/// Where the round stands after a [`RoundMachine::step`].
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub enum Step {
    /// The engine needs an answer before it can go on.
    Ask(Ask),
    /// The round is over; the machine is ready for the next
    /// [`Answer::Bets`].
    RoundOver(Box<Finished>),
}

/// What the caller answers with.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// One bet per seat: deal a new round. Only legal between rounds.
    Bets(Vec<f64>),
    /// Take or decline insurance.
    Insurance(bool),
    /// Play the pending hand.
    Action(Action),
}

/// A `step` was refused. Nothing is consumed when one of these is
/// returned except `CardsExhausted`, which ends the round.
#[derive(Debug, Clone, PartialEq)]
pub enum StepError {
    /// An answer arrived with nothing pending.
    NothingPending,
    /// [`Answer::Bets`] arrived while a round was still in progress.
    RoundInProgress,
    /// The answer was of the wrong kind for the pending ask.
    WrongAnswer { pending: AskKind },
    /// The action is not in the pending ask's valid set.
    IllegalAction(Action),
    /// Wrong number of bets for the table.
    BetCount { expected: usize, got: usize },
    /// Wrong number of starting bankrolls for the table.
    BankrollCount { expected: usize, got: usize },
    /// A starting bankroll was non-finite.
    InvalidBankroll { seat: usize, money: f64 },
    /// A bet fell outside the table limits.
    BetOutsideLimits {
        seat: usize,
        bet: f64,
        min: f64,
        max: f64,
    },
    /// A bet exceeded that seat's bankroll.
    BetExceedsBankroll { seat: usize, bet: f64, money: f64 },
    /// The card source ran dry mid-round. Only an injected stream can do
    /// this; a shoe recycles.
    CardsExhausted,
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StepError::NothingPending => write!(f, "no decision pending"),
            StepError::RoundInProgress => {
                write!(f, "a round is already in progress; answer the pending step")
            }
            StepError::WrongAnswer { pending } => {
                write!(f, "the pending step is a {pending:?} question")
            }
            StepError::IllegalAction(action) => {
                write!(f, "action '{}' is not legal here", action.as_str())
            }
            StepError::BetCount { expected, got } => {
                write!(f, "expected {expected} bets, got {got}")
            }
            StepError::BankrollCount { expected, got } => {
                write!(f, "expected {expected} bankrolls, got {got}")
            }
            StepError::InvalidBankroll { seat, money } => {
                write!(f, "seat {seat}: bankroll {money} must be finite")
            }
            StepError::BetOutsideLimits {
                seat,
                bet,
                min,
                max,
            } => {
                write!(
                    f,
                    "seat {seat}: bet {bet} outside table limits [{min}, {max}]"
                )
            }
            StepError::BetExceedsBankroll { seat, bet, money } => {
                write!(f, "seat {seat}: bet {bet} exceeds bankroll {money}")
            }
            StepError::CardsExhausted => write!(f, "card stream exhausted mid-round"),
        }
    }
}

impl std::error::Error for StepError {}

/// The pending question, reduced to what validating the next answer
/// needs. Cheap to copy, so a wrapper can read it without cloning an ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    pub kind: AskKind,
    pub valid: ValidActions,
}

/// One answer in the replay log. Bets are not logged -- they live on the
/// round and are handed to the decider directly.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reply {
    Insure(bool),
    Act(Action),
}

/// A round in flight: the bets it was dealt on, every answer given so
/// far, and what it is waiting for.
struct LiveRound {
    bets: Vec<f64>,
    bankrolls: Vec<f64>,
    log: Vec<Reply>,
    pending: Option<Pending>,
}

/// The replay decider. Answers questions 0..log.len() from the log, then
/// records the next one and stands the round out so it unwinds.
struct ReplayDecider<'a> {
    bets: &'a [f64],
    log: &'a [Reply],
    next: usize,
    ask: Option<Ask>,
    strategy_callbacks: bool,
}

impl<'a> ReplayDecider<'a> {
    fn new(bets: &'a [f64], log: &'a [Reply]) -> Self {
        ReplayDecider {
            bets,
            log,
            next: 0,
            ask: None,
            strategy_callbacks: false,
        }
    }

    /// The logged reply for this question, or `None` if we have reached
    /// the frontier -- in which case `build` is recorded as the ask the
    /// caller must now answer.
    fn replay_or_record(&mut self, build: impl FnOnce() -> Ask) -> Option<Reply> {
        let index = self.next;
        self.next += 1;
        if let Some(reply) = self.log.get(index) {
            return Some(*reply);
        }
        if self.ask.is_none() {
            self.ask = Some(build());
        }
        None
    }
}

impl Decider for ReplayDecider<'_> {
    fn bet(&mut self, seat: usize, _rules: &Rules, _money: f64) -> f64 {
        // Bets arrive with the round (validated by the machine); they are
        // not part of the question log.
        self.bets[seat]
    }

    fn wants_insurance(&mut self, seat: usize, players: &[PlayerRound], dealer_up: Rank) -> bool {
        let reply = self.replay_or_record(|| Ask {
            kind: AskKind::Insurance,
            seat,
            hand_index: 0,
            valid: ValidActions::default(),
            players: snapshot_players(players),
            dealer_up,
        });
        match reply {
            Some(Reply::Insure(yes)) => yes,
            // Past the frontier (or, unreachably, a log entry of the
            // wrong kind): decline, so the round unwinds. Discarded.
            Some(Reply::Act(_)) | None => false,
        }
    }

    fn ask_unaffordable_insurance(&self) -> bool {
        self.strategy_callbacks
    }

    fn decide(
        &mut self,
        seat: usize,
        hand_index: usize,
        phase: DecisionPhase,
        players: &[PlayerRound],
        dealer_up: Rank,
        valid: &ValidActions,
    ) -> Action {
        let (kind, valid) = match phase {
            DecisionPhase::EarlySurrender if self.strategy_callbacks => {
                (AskKind::EarlySurrender, *valid)
            }
            DecisionPhase::EarlySurrender => (
                AskKind::EarlySurrender,
                ValidActions {
                    surrender: valid.surrender,
                    ..ValidActions::stand_only()
                },
            ),
            DecisionPhase::Play => (AskKind::Play, *valid),
        };
        let reply = self.replay_or_record(|| Ask {
            kind,
            seat,
            hand_index,
            valid,
            players: snapshot_players(players),
            dealer_up,
        });
        match reply {
            Some(Reply::Act(action)) => action,
            // Past the frontier: stand, so the round ends and the replay
            // can be thrown away.
            Some(Reply::Insure(_)) | None => Action::Stand,
        }
    }
}

/// Counts dealt cards so a finished round can report `cards_consumed`,
/// which the plain shoe does not track per round.
struct Tally<S: DealSource> {
    inner: S,
    dealt: u64,
}

impl<S: DealSource> DealSource for Tally<S> {
    fn begin_round(&mut self) {
        self.inner.begin_round()
    }
    fn end_round(&mut self) {
        self.inner.end_round()
    }
    fn deal(&mut self) -> Result<Rank, OutOfCards> {
        let card = self.inner.deal()?;
        self.dealt += 1;
        Ok(card)
    }
    fn cards_remaining(&self) -> usize {
        self.inner.cards_remaining()
    }
    fn remaining_rank_counts(&self) -> [u32; 13] {
        self.inner.remaining_rank_counts()
    }
    fn draws_without_replacement(&self) -> bool {
        self.inner.draws_without_replacement()
    }
}

/// A table's card source: a seeded shoe for real play, or an injected
/// stream for tests and replays.
#[derive(Clone)]
pub enum Source {
    Shoe(Box<Shoe>),
    Stream(CardStream),
}

impl Source {
    /// A real shoe built from the rules (num_decks, penetration,
    /// burn_cards, CSM) and the shuffle options, seeded deterministically.
    pub fn shoe(
        rules: &Rules,
        shuffle_type: &str,
        shuffle_count: Option<u32>,
        seed: u64,
    ) -> Result<Self, String> {
        let options = ShoeOptions {
            num_decks: rules.num_decks,
            penetration: rules.penetration,
            burn_cards: rules.burn_cards,
            use_csm: rules.use_csm,
            shuffle_style: ShuffleStyle::from_name(shuffle_type)?,
            shuffle_count,
        };
        let rng = Xoshiro256PlusPlus::seed_from_u64(seed);
        Ok(Source::Shoe(Box::new(Shoe::new(options, rng))))
    }

    /// A fixed card sequence, dealt in order and never shuffled.
    pub fn stream(cards: Vec<Rank>) -> Self {
        Source::Stream(CardStream::new(cards))
    }
}

impl DealSource for Source {
    fn begin_round(&mut self) {
        match self {
            Source::Shoe(s) => s.begin_round(),
            Source::Stream(s) => s.begin_round(),
        }
    }
    fn end_round(&mut self) {
        match self {
            Source::Shoe(s) => s.end_round(),
            Source::Stream(s) => s.end_round(),
        }
    }
    fn deal(&mut self) -> Result<Rank, OutOfCards> {
        match self {
            Source::Shoe(s) => s.deal(),
            Source::Stream(s) => s.deal(),
        }
    }
    fn cards_remaining(&self) -> usize {
        match self {
            Source::Shoe(s) => s.cards_remaining(),
            Source::Stream(s) => s.cards_remaining(),
        }
    }
    fn remaining_rank_counts(&self) -> [u32; 13] {
        match self {
            Source::Shoe(s) => s.remaining_rank_counts(),
            Source::Stream(s) => s.remaining_rank_counts(),
        }
    }
    fn draws_without_replacement(&self) -> bool {
        match self {
            Source::Shoe(s) => s.draws_without_replacement(),
            Source::Stream(s) => s.draws_without_replacement(),
        }
    }
}

/// A resumable interactive blackjack table over one persistent card
/// source. See the module docs for how control is inverted.
///
/// The shoe persists across rounds, so penetration, burn cards, CSM
/// behavior and mid-round exhaustion recycling follow the exact cut-card
/// semantics the batch engine implements. Per-seat bankrolls persist too,
/// and bets are validated against them.
pub struct RoundMachine<S: DealSource + Clone> {
    rules: Rules,
    cfg: RoundConfig,
    /// The card source as of the last COMPLETED round; every replay
    /// starts from a clone of this.
    source: S,
    money: Vec<f64>,
    round: Option<LiveRound>,
    strategy_callbacks: bool,
}

impl<S: DealSource + Clone> RoundMachine<S> {
    /// Open a table with one bankroll per seat.
    pub fn new(rules: Rules, source: S, bankrolls: Vec<f64>) -> Self {
        RoundMachine {
            rules,
            cfg: RoundConfig {
                initial_bankroll: 0.0,
                conditional_settlement: false,
            },
            source,
            money: bankrolls,
            round: None,
            strategy_callbacks: false,
        }
    }

    /// Provide the legacy strategy action list and insurance callback timing.
    pub fn with_strategy_callbacks(mut self) -> Self {
        self.strategy_callbacks = true;
        self
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// Per-seat bankrolls as of the last completed round.
    pub fn money(&self) -> &[f64] {
        &self.money
    }

    pub fn n_players(&self) -> usize {
        self.money.len()
    }

    /// True between the [`Answer::Bets`] that dealt a round and its
    /// [`Step::RoundOver`].
    pub fn round_active(&self) -> bool {
        self.round.is_some()
    }

    /// What the engine is waiting for, if anything.
    pub fn pending(&self) -> Option<Pending> {
        self.round.as_ref().and_then(|r| r.pending)
    }

    /// Answer the machine and run the engine to its next question.
    ///
    /// [`Answer::Bets`] deals a fresh round (and may run straight to
    /// [`Step::RoundOver`], e.g. on dealt blackjacks);
    /// [`Answer::Insurance`] and [`Answer::Action`] answer the pending
    /// ask. A rejected answer changes nothing, so the pending ask
    /// survives it.
    pub fn step(&mut self, answer: Answer) -> Result<Step, StepError> {
        match answer {
            Answer::Bets(bets) => self.begin_round_with_bankrolls(bets, self.money.clone()),
            Answer::Insurance(yes) => {
                self.push(Reply::Insure(yes), |pending| match pending.kind {
                    AskKind::Insurance => Ok(()),
                    kind => Err(StepError::WrongAnswer { pending: kind }),
                })?;
                self.replay()
            }
            Answer::Action(action) => {
                self.push(Reply::Act(action), |pending| match pending.kind {
                    AskKind::EarlySurrender | AskKind::Play => {
                        if pending.valid.contains(action) {
                            Ok(())
                        } else {
                            Err(StepError::IllegalAction(action))
                        }
                    }
                    kind => Err(StepError::WrongAnswer { pending: kind }),
                })?;
                self.replay()
            }
        }
    }

    /// Start a round using balances supplied by the caller, preserving the shoe.
    /// Publish the new balances only when the round settles.
    pub fn begin_round_with_bankrolls(
        &mut self,
        bets: Vec<f64>,
        bankrolls: Vec<f64>,
    ) -> Result<Step, StepError> {
        self.accept_wagers(bets, bankrolls)?;
        self.replay()
    }

    fn accept_wagers(&mut self, bets: Vec<f64>, bankrolls: Vec<f64>) -> Result<(), StepError> {
        if self.round.is_some() {
            return Err(StepError::RoundInProgress);
        }
        let expected = self.n_players();
        if bankrolls.len() != expected {
            return Err(StepError::BankrollCount {
                expected,
                got: bankrolls.len(),
            });
        }
        if bets.len() != expected {
            return Err(StepError::BetCount {
                expected,
                got: bets.len(),
            });
        }
        let limits = self.rules.min_bet..=self.rules.max_bet;
        for (seat, (&bet, &money)) in bets.iter().zip(&bankrolls).enumerate() {
            if !bet.is_finite() || !limits.contains(&bet) {
                return Err(StepError::BetOutsideLimits {
                    seat,
                    bet,
                    min: self.rules.min_bet,
                    max: self.rules.max_bet,
                });
            }
            if !money.is_finite() {
                return Err(StepError::InvalidBankroll { seat, money });
            }
            if bet > money {
                return Err(StepError::BetExceedsBankroll { seat, bet, money });
            }
        }
        self.round = Some(LiveRound {
            bets,
            bankrolls,
            log: Vec::new(),
            pending: None,
        });
        Ok(())
    }

    /// Validate an answer against the pending ask and append it to the
    /// log. Nothing is appended if `check` refuses.
    fn push(
        &mut self,
        reply: Reply,
        check: impl FnOnce(Pending) -> Result<(), StepError>,
    ) -> Result<(), StepError> {
        let round = self.round.as_mut().ok_or(StepError::NothingPending)?;
        let pending = round.pending.ok_or(StepError::NothingPending)?;
        check(pending)?;
        round.log.push(reply);
        round.pending = None;
        Ok(())
    }

    /// Play the round again from the committed shoe, answering from the
    /// log, and stop at the first question the log does not cover.
    fn replay(&mut self) -> Result<Step, StepError> {
        let RoundMachine {
            rules,
            cfg,
            source,
            money,
            round,
            strategy_callbacks,
        } = self;
        let live = round.as_mut().expect("replay with no live round");

        let mut scratch = Tally {
            inner: source.clone(),
            dealt: 0,
        };
        let mut decider = ReplayDecider::new(&live.bets, &live.log);
        decider.strategy_callbacks = *strategy_callbacks;
        let seats: Vec<PlayerRound> = live
            .bankrolls
            .iter()
            .copied()
            .map(PlayerRound::new)
            .collect();
        let outcome = play_round(&mut scratch, rules, cfg, &mut decider, seats);
        let ask = decider.ask.take();

        // A new question means everything after it was speculative --
        // including an OutOfCards the real continuation might never reach
        // -- so the whole replay past that point is discarded.
        if let Some(ask) = ask {
            live.pending = Some(Pending {
                kind: ask.kind,
                valid: ask.valid,
            });
            return Ok(Step::Ask(ask));
        }

        match outcome {
            Ok(result) => {
                for (seat, player) in result.players.iter().enumerate() {
                    money[seat] = player.money;
                }
                *source = scratch.inner;
                let record = make_record(result, scratch.dealt as u32);
                *round = None;
                Ok(Step::RoundOver(Box::new(Finished {
                    record,
                    money: money.clone(),
                })))
            }
            Err(OutOfCards) => {
                // Every answer used was real, so this exhaustion is real:
                // the round cannot be finished and the table is done.
                *round = None;
                Err(StepError::CardsExhausted)
            }
        }
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    // From this crate: cargo kani --harness one_seat_wager_acceptance
    #[kani::proof]
    #[kani::unwind(3)]
    fn one_seat_wager_acceptance() {
        let bet = f64::from_bits(kani::any());
        let bankroll = f64::from_bits(kani::any());
        let min_bet = f64::from_bits(kani::any());
        let max_bet = f64::from_bits(kani::any());

        let rules = Rules {
            min_bet,
            max_bet,
            ..Rules::default()
        };
        let starting_balance = 1000.0;
        let source = CardStream::new(vec![Rank::Ten]);
        let mut table = RoundMachine::new(rules, source, vec![starting_balance]);
        // This is the state transition called by begin_round_with_bankrolls
        // before it starts dealing, including when called through step.
        let result = table.accept_wagers(vec![bet], vec![bankroll]);

        // A binary64 value is finite exactly when its exponent is not all ones.
        const EXPONENT: u64 = 0x7ff0_0000_0000_0000;
        let bet_is_finite = bet.to_bits() & EXPONENT != EXPONENT;
        let bankroll_is_finite = bankroll.to_bits() & EXPONENT != EXPONENT;
        let valid = bet_is_finite
            && bankroll_is_finite
            && min_bet <= bet
            && bet <= max_bet
            && bet <= bankroll;

        kani::cover!(valid, "a valid wager is reachable");
        kani::cover!(bet.is_nan(), "a NaN wager is reachable");
        kani::cover!(bet.is_infinite(), "an infinite wager is reachable");

        assert_eq!(result.is_ok(), valid);
        assert_eq!(table.round_active(), valid);
        assert_eq!(table.money(), &[starting_balance]);
        assert_eq!(table.source.consumed(), 0);
        if !valid {
            assert!(matches!(
                result,
                Err(StepError::BetOutsideLimits { .. }
                    | StepError::InvalidBankroll { .. }
                    | StepError::BetExceedsBankroll { .. })
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::round::RoundResult;
    #[cfg(feature = "serde")]
    use crate::rules::DoubleOn;

    fn stream(codes: &[u8]) -> Source {
        Source::stream(codes.iter().map(|c| Rank::from_code(*c).unwrap()).collect())
    }

    fn table(codes: &[u8]) -> RoundMachine<Source> {
        RoundMachine::new(
            Rules {
                min_bet: 10.0,
                ..Default::default()
            },
            stream(codes),
            vec![1000.0],
        )
    }

    fn ask(step: &Step) -> &Ask {
        match step {
            Step::Ask(a) => a,
            Step::RoundOver(_) => panic!("expected an ask, got round_over"),
        }
    }

    fn finished(step: &Step) -> &Finished {
        match step {
            Step::Ask(a) => panic!("expected round_over, got {:?}", a.kind),
            Step::RoundOver(f) => f,
        }
    }

    #[test]
    fn a_round_runs_to_the_first_question_then_resumes() {
        // Player 10,6 vs dealer 9; hit a 5 to 21, then stand.
        let mut t = table(&[10, 9, 6, 8, 5]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        let a = ask(&step);
        assert_eq!(a.kind, AskKind::Play);
        assert_eq!(a.dealer_up, Rank::Nine);
        assert_eq!(a.players[0].hands, vec![vec![10, 6]]);
        assert!(t.round_active());

        let step = t.step(Answer::Action(Action::Hit)).unwrap();
        assert_eq!(ask(&step).players[0].hands, vec![vec![10, 6, 5]]);

        let step = t.step(Answer::Action(Action::Stand)).unwrap();
        let f = finished(&step);
        assert_eq!(f.record.players[0].hands, vec![vec![10, 6, 5]]);
        assert_eq!(f.record.players[0].winners, vec!["player"]);
        assert!(!t.round_active());
        assert_eq!(t.money(), &[1010.0]);
    }

    #[test]
    fn the_shoe_advances_by_exactly_the_cards_the_round_consumed() {
        // Two rounds off one stream; the second must start where the
        // first stopped, which is only true if the speculative replays
        // left the source alone.
        let mut t = table(&[10, 9, 6, 8, /* round 2 */ 2, 5, 9, 10, 7]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        assert_eq!(ask(&step).players[0].hands, vec![vec![10, 6]]);
        let step = t.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(finished(&step).record.cards_consumed, 4);

        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        let a = ask(&step);
        assert_eq!(a.players[0].hands, vec![vec![2, 9]]);
        assert_eq!(a.dealer_up, Rank::Five);
    }

    #[test]
    fn a_split_crossing_the_cut_card_reshuffles_at_the_next_round() {
        use crate::shoe::OrderingGen;

        let rules = Rules {
            allow_insurance: false,
            penetration: 0.1, // Five cards into a single deck.
            ..Default::default()
        };
        let options = ShoeOptions::classic(rules.num_decks, rules.penetration, rules.burn_cards);
        let (seed, mut ordering) = (0..256)
            .find_map(|seed| {
                let ordering = OrderingGen::new(&options, Xoshiro256PlusPlus::seed_from_u64(seed));
                let cards = ordering.current();
                // A splittable pair against a hard dealer total that stands.
                let dealer_total = cards[1].bj_value() + cards[3].bj_value();
                (cards[0] == cards[2]
                    && cards[0] != Rank::Ace
                    && cards[1] != Rank::Ace
                    && cards[3] != Rank::Ace
                    && dealer_total >= 17)
                    .then_some((seed, ordering))
            })
            .expect("a split against a pat dealer in the seed range");
        let codes = |cards: &[Rank]| {
            cards
                .iter()
                .map(|card| u32::from(card.code()))
                .collect::<Vec<_>>()
        };
        let first = codes(&ordering.current()[..6]);
        let source = Source::shoe(&rules, "perfect", None, seed).unwrap();
        let mut table = RoundMachine::new(rules, source, vec![100.0]);

        let step = table.step(Answer::Bets(vec![10.0])).unwrap();
        assert!(ask(&step).valid.split);
        let step = table.step(Answer::Action(Action::Split)).unwrap();
        let split_hands = vec![vec![first[0], first[4]], vec![first[2], first[5]]];
        assert_eq!(ask(&step).players[0].hands, split_hands);
        assert_eq!(table.source.cards_remaining(), 52);

        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(ask(&step).hand_index, 1);
        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        let record = &finished(&step).record;
        assert_eq!(record.players[0].hands, split_hands);
        assert_eq!(record.dealer_cards, vec![first[1], first[3]]);
        assert_eq!(record.cards_consumed, 6);
        assert_eq!(table.source.cards_remaining(), 46);

        ordering.advance();
        let second = codes(&ordering.current()[..4]);
        let mut step = table.step(Answer::Bets(vec![10.0])).unwrap();
        while let Step::Ask(_) = step {
            step = table.step(Answer::Action(Action::Stand)).unwrap();
        }
        let record = &finished(&step).record;
        assert_eq!(record.players[0].first_cards, vec![second[0], second[2]]);
        assert_eq!(record.dealer_cards[..2], [second[1], second[3]]);
        assert_eq!(
            table.source.cards_remaining(),
            52 - record.cards_consumed as usize
        );
    }

    #[test]
    fn a_split_that_exhausts_the_shoe_recycles_only_discards() {
        let rules = Rules {
            penetration: 1.0,
            allow_insurance: false,
            ..Default::default()
        };
        let mut shoe = Shoe::new(
            ShoeOptions::classic(1, rules.penetration, 0),
            Xoshiro256PlusPlus::seed_from_u64(3434),
        );
        shoe.begin_round();
        for _ in 0..45 {
            shoe.deal().unwrap();
        }
        shoe.end_round();
        assert_eq!(shoe.cards_remaining(), 7);
        let mut table = RoundMachine::new(rules, shoe, vec![100.0, 100.0]);

        // The dealer has 19. Seat 0 stands on 20, then seat 1 splits kings.
        let step = table.step(Answer::Bets(vec![10.0, 10.0])).unwrap();
        assert_eq!(ask(&step).seat, 0);
        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(ask(&step).seat, 1);
        assert!(ask(&step).valid.split);
        let step = table.step(Answer::Action(Action::Split)).unwrap();
        // The eight is the last card of the original shoe. The jack is recycled.
        let split_hands = vec![vec![13, 8], vec![13, 11]];
        assert_eq!(ask(&step).players[1].hands, split_hands);
        assert_eq!(table.source.mid_round_reshuffles, 0);
        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(ask(&step).hand_index, 1);
        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        let record = &finished(&step).record;
        assert_eq!(record.cards_consumed, 8);
        assert_eq!(record.dealer_cards, [9, 13]);
        assert_eq!(record.players[0].hands, vec![vec![10, 10]]);
        assert_eq!(record.players[0].winners, ["player"]);
        assert_eq!(record.players[1].hands, split_hands);
        assert_eq!(record.players[1].winners, ["dealer", "player"]);
        assert_eq!(table.money(), &[110.0, 100.0]);
        assert_eq!(table.source.mid_round_reshuffles, 1);
        assert_eq!(table.source.cards_remaining(), 44);

        // A full deck minus the eight exposed cards is the remaining shoe.
        let mut expected_counts = [4; 13];
        for rank in [10, 13, 9, 10, 13, 13, 8, 11] {
            expected_counts[rank - 1] -= 1;
        }
        assert_eq!(table.source.remaining_rank_counts(), expected_counts);

        let step = table.step(Answer::Bets(vec![10.0, 10.0])).unwrap();
        assert_eq!(ask(&step).players[0].hands, vec![vec![13, 4]]);
        assert_eq!(ask(&step).players[1].hands, vec![vec![6, 1]]);
        let _ = table.step(Answer::Action(Action::Stand)).unwrap();
        let step = table.step(Answer::Action(Action::Stand)).unwrap();
        let record = &finished(&step).record;
        assert_eq!(record.dealer_cards, [11, 12]);
        assert_eq!(record.cards_consumed, 6);
        assert_eq!(table.money(), &[100.0, 90.0]);
        assert_eq!(table.source.mid_round_reshuffles, 1);
        assert_eq!(table.source.cards_remaining(), 38);
    }

    #[test]
    fn a_rejected_answer_leaves_the_pending_question_intact() {
        let mut t = table(&[10, 9, 6, 8, 5]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        let valid_before = ask(&step).valid;

        assert_eq!(
            t.step(Answer::Action(Action::Split)).unwrap_err(),
            StepError::IllegalAction(Action::Split)
        );
        assert_eq!(
            t.step(Answer::Insurance(true)).unwrap_err(),
            StepError::WrongAnswer {
                pending: AskKind::Play
            }
        );
        assert_eq!(
            t.step(Answer::Bets(vec![10.0])).unwrap_err(),
            StepError::RoundInProgress
        );
        assert_eq!(t.pending().unwrap().valid, valid_before);

        // ...and the round still finishes normally.
        assert!(matches!(
            t.step(Answer::Action(Action::Stand)).unwrap(),
            Step::RoundOver(_)
        ));
    }

    #[test]
    fn bets_are_validated_against_the_table_and_the_bankroll() {
        let mut t = table(&[10, 9, 6, 8]);
        for bet in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                t.step(Answer::Bets(vec![bet])),
                Err(StepError::BetOutsideLimits { .. })
            ));
            assert!(!t.round_active());
            assert_eq!(t.money(), &[1000.0]);
        }
        assert_eq!(
            t.step(Answer::Bets(vec![10.0, 10.0])).unwrap_err(),
            StepError::BetCount {
                expected: 1,
                got: 2
            }
        );
        assert_eq!(
            t.step(Answer::Bets(vec![5.0])).unwrap_err(),
            StepError::BetOutsideLimits {
                seat: 0,
                bet: 5.0,
                min: 10.0,
                max: 100.0
            }
        );
        assert_eq!(
            t.step(Answer::Action(Action::Hit)).unwrap_err(),
            StepError::NothingPending
        );

        let mut broke = RoundMachine::new(
            Rules {
                min_bet: 10.0,
                ..Default::default()
            },
            stream(&[10, 9, 6, 8]),
            vec![5.0],
        );
        assert_eq!(
            broke.step(Answer::Bets(vec![10.0])).unwrap_err(),
            StepError::BetExceedsBankroll {
                seat: 0,
                bet: 10.0,
                money: 5.0
            }
        );
    }

    #[test]
    fn a_stream_too_short_to_deal_reports_exhaustion() {
        let mut t = table(&[10, 9, 6]);
        assert_eq!(
            t.step(Answer::Bets(vec![10.0])).unwrap_err(),
            StepError::CardsExhausted
        );
        assert!(!t.round_active());
    }

    /// The speculative tail stands hands out, which makes the dealer
    /// draw where a real hit-to-bust would not. A stream with exactly
    /// enough cards for the real line therefore has to survive the
    /// question that precedes it: the replay's own exhaustion is
    /// discarded along with the rest of the speculation.
    #[test]
    fn speculative_exhaustion_never_surfaces_as_an_error() {
        // Player 10,6 vs dealer 6; hitting the 10 busts, after which no
        // hand is live and the dealer draws nothing -- so four cards is
        // the whole round. Standing instead would send the dealer to the
        // (absent) fifth card.
        let mut t = table(&[10, 6, 6, 8, 10]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        assert_eq!(ask(&step).kind, AskKind::Play);
        let step = t.step(Answer::Action(Action::Hit)).unwrap();
        let f = finished(&step);
        assert_eq!(f.record.players[0].hands, vec![vec![10, 6, 10]]);
        assert_eq!(f.record.players[0].winners, vec!["dealer"]);
    }

    /// Insurance is a real fork, not a formality: the two answers to the
    /// same deal settle differently, which is what proves the answer
    /// reached the engine rather than being defaulted by the replay.
    #[test]
    fn insurance_is_asked_first_and_both_answers_reach_the_engine() {
        // Dealer shows an ace over a ten, so insurance pays; the player
        // holds 10,6 and loses the main bet either way.
        let deal = [10, 1, 6, 10];
        let insured = |take: bool| {
            let mut t = RoundMachine::new(
                Rules {
                    min_bet: 10.0,
                    ..Default::default()
                },
                stream(&deal),
                vec![1000.0],
            );
            let step = t.step(Answer::Bets(vec![10.0])).unwrap();
            assert_eq!(ask(&step).kind, AskKind::Insurance);
            // An insurance ask carries no actions; it takes a yes/no.
            assert_eq!(ask(&step).valid, ValidActions::default());

            let step = t.step(Answer::Insurance(take)).unwrap();
            // No peek, so the round runs on to the play decision.
            assert_eq!(ask(&step).kind, AskKind::Play);
            let step = t.step(Answer::Action(Action::Stand)).unwrap();
            finished(&step).record.players[0].net
        };
        // 5 staked, 15 back, 10 bet lost: the hedge is exactly even.
        assert_eq!(insured(true), 0.0);
        assert_eq!(insured(false), -10.0);
    }

    #[test]
    fn a_seat_cannot_buy_insurance_with_its_entire_bankroll_wagered() {
        let mut t = table(&[10, 1, 6, 9]);
        let step = t
            .begin_round_with_bankrolls(vec![10.0], vec![10.0])
            .unwrap();
        let a = ask(&step);
        assert_eq!(a.kind, AskKind::Play);
        assert_eq!(a.players[0].money, 0.0);
        assert!(!a.valid.double);
        t.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(t.money(), &[0.0]);
    }

    #[test]
    fn hit_split_aces_allows_a_hit_after_the_replacement_card() {
        let mut t = RoundMachine::new(
            Rules {
                hit_split_aces: true,
                ..Default::default()
            },
            stream(&[1, 9, 1, 8, 4, 5, 6]),
            vec![100.0],
        );
        t.step(Answer::Bets(vec![10.0])).unwrap();
        let step = t.step(Answer::Action(Action::Split)).unwrap();
        assert!(ask(&step).valid.hit);
        assert!(!ask(&step).valid.double);
        let step = t.step(Answer::Action(Action::Hit)).unwrap();
        assert_eq!(ask(&step).players[0].hands[0], vec![1, 4, 6]);
    }

    #[test]
    fn aces_can_be_resplit_without_enabling_hits() {
        let mut t = RoundMachine::new(
            Rules {
                allow_resplitting: true,
                resplit_aces: true,
                ..Default::default()
            },
            stream(&[1, 9, 1, 8, 1, 5, 8, 9]),
            vec![100.0],
        );
        t.step(Answer::Bets(vec![10.0])).unwrap();
        let step = t.step(Answer::Action(Action::Split)).unwrap();
        assert!(ask(&step).valid.split);
        assert!(!ask(&step).valid.hit);
        let step = t.step(Answer::Action(Action::Split)).unwrap();
        assert_eq!(
            finished(&step).record.players[0].hands,
            vec![vec![1, 8], vec![1, 5], vec![1, 9]]
        );
    }

    #[test]
    fn split_round_replay_matches_direct_play_after_a_rejected_action() {
        struct Script<'a>(std::slice::Iter<'a, (usize, Action)>);

        impl Decider for Script<'_> {
            fn bet(&mut self, _: usize, _: &Rules, _: f64) -> f64 {
                10.0
            }

            fn wants_insurance(&mut self, _: usize, _: &[PlayerRound], _: Rank) -> bool {
                panic!("the dealer shows a nine")
            }

            fn decide(
                &mut self,
                seat: usize,
                hand_index: usize,
                phase: DecisionPhase,
                _: &[PlayerRound],
                _: Rank,
                valid: &ValidActions,
            ) -> Action {
                let &(expected_hand, action) = self.0.next().expect("unexpected play decision");
                assert_eq!(seat, 0);
                assert_eq!(hand_index, expected_hand);
                assert!(matches!(phase, DecisionPhase::Play));
                assert!(valid.contains(action));
                action
            }
        }

        let rules = Rules {
            allow_double_after_split: true,
            ..Default::default()
        };
        // The dealer stands on 17. The first split hand doubles and busts
        // on a ten. The second hits twice to 20. Leave a second round in
        // the stream to check the committed position after settlement.
        let cards = [
            8, 9, 8, 8, 9, 3, 10, 2, 7, /* next round */ 2, 5, 9, 10, 7,
        ];
        let actions = [
            (0, Action::Split),
            (0, Action::Double),
            (1, Action::Hit),
            (1, Action::Hit),
            (1, Action::Stand),
        ];
        let source = stream(&cards);
        let mut direct_source = source.clone();
        let mut table = RoundMachine::new(rules.clone(), source, vec![100.0]);
        let mut script = Script(actions.iter());
        let direct = play_round(
            &mut direct_source,
            &rules,
            &table.cfg,
            &mut script,
            vec![PlayerRound::new(100.0)],
        )
        .unwrap();
        assert!(script.0.next().is_none());
        let consumed = cards.len() - direct_source.cards_remaining();
        let direct = make_record(direct, consumed as u32);

        let mut step = table.step(Answer::Bets(vec![10.0])).unwrap();
        for (index, &(hand_index, action)) in actions.iter().enumerate() {
            let decision = ask(&step);
            assert_eq!(decision.hand_index, hand_index);
            assert!(decision.valid.contains(action));
            assert_eq!(table.money(), &[100.0]);
            assert_eq!(table.source.cards_remaining(), cards.len());
            if index == 2 {
                let pending = table.pending();
                assert_eq!(
                    table.step(Answer::Action(Action::Split)).unwrap_err(),
                    StepError::IllegalAction(Action::Split)
                );
                assert_eq!(table.pending(), pending);
                assert_eq!(
                    table.round.as_ref().unwrap().log,
                    [Reply::Act(Action::Split), Reply::Act(Action::Double)]
                );
            }
            if index == 3 {
                assert_eq!(decision.players[0].hands[1], [8, 3, 2]);
            }
            step = table.step(Answer::Action(action)).unwrap();
        }

        let replay = &finished(&step).record;
        assert_eq!(replay.dealer_cards, direct.dealer_cards);
        assert_eq!(replay.cards_consumed, direct.cards_consumed);
        assert_eq!(replay.cards_consumed, 9);
        let (actual, expected) = (&replay.players[0], &direct.players[0]);
        assert_eq!(actual.hands, expected.hands);
        assert_eq!(actual.actions, expected.actions);
        assert_eq!(actual.winners, expected.winners);
        assert_eq!(actual.original_bets, expected.original_bets);
        assert_eq!(actual.bets, expected.bets);
        assert_eq!(actual.total_bet, expected.total_bet);
        assert_eq!(actual.total_bet, 30.0);
        assert_eq!(actual.net, expected.net);
        assert_eq!(actual.money, expected.money);
        assert_eq!(table.money(), &[90.0]);
        assert_eq!(
            table.source.cards_remaining(),
            direct_source.cards_remaining()
        );
        assert!(!table.round_active());

        let next = table.step(Answer::Bets(vec![10.0])).unwrap();
        assert_eq!(ask(&next).dealer_up, Rank::Five);
        assert_eq!(ask(&next).players[0].hands, vec![vec![2, 9]]);
    }

    #[test]
    fn five_card_charlie_wins_unless_the_dealer_has_a_natural() {
        for (hole_card, winner, bankroll) in [(2, "player", 110.0), (1, "dealer", 90.0)] {
            let mut t = RoundMachine::new(
                Rules {
                    five_card_charlie: true,
                    ..Default::default()
                },
                stream(&[2, 10, 2, hole_card, 2, 2, 2]),
                vec![100.0],
            );
            t.step(Answer::Bets(vec![10.0])).unwrap();
            t.step(Answer::Action(Action::Hit)).unwrap();
            t.step(Answer::Action(Action::Hit)).unwrap();
            let step = t.step(Answer::Action(Action::Hit)).unwrap();
            let result = &finished(&step).record;
            assert_eq!(result.players[0].winners, vec![winner]);
            assert_eq!(result.cards_consumed, 7);
            assert_eq!(t.money(), &[bankroll]);
        }
    }

    fn stand_round<S: DealSource>(
        source: &mut S,
        rules: &Rules,
        conditional_settlement: bool,
    ) -> Result<RoundResult, OutOfCards> {
        let config = RoundConfig {
            initial_bankroll: 100.0,
            conditional_settlement,
        };
        let mut decider = ReplayDecider::new(&[10.0], &[Reply::Act(Action::Stand)]);
        play_round(
            source,
            rules,
            &config,
            &mut decider,
            vec![PlayerRound::new(100.0)],
        )
    }

    fn for_each_draw_order(cards: &mut [u8], offset: usize, visit: &mut impl FnMut(&[u8])) {
        if offset == cards.len() {
            visit(cards);
            return;
        }
        for index in offset..cards.len() {
            cards.swap(offset, index);
            for_each_draw_order(cards, offset + 1, visit);
            cards.swap(offset, index);
        }
    }

    #[test]
    fn conditional_settlement_matches_every_short_shoe_draw_order() {
        for dealer_hit_soft_17 in [false, true] {
            let rules = Rules {
                dealer_peek: true,
                allow_insurance: false,
                dealer_hit_soft_17,
                ..Rules::default()
            };
            let mut actual_nets = Vec::new();
            let mut estimates = Vec::new();
            // The two twos are separate cards, so enumerate labeled orders.
            for_each_draw_order(&mut [2, 6, 2, 11, 3, 4], 0, &mut |draws| {
                let mut cards = vec![10, 1, 10, 6]; // player 20 vs dealer soft 17
                cards.extend_from_slice(draws);
                let actual = stand_round(&mut stream(&cards), &rules, false).unwrap();
                let estimated = stand_round(&mut stream(&cards), &rules, true).unwrap();
                actual_nets.push(actual.players[0].net());
                estimates.push(estimated.conditional_net.unwrap());
                assert_eq!(estimated.dealer.ranks(), actual.dealer.ranks());
                assert_eq!(estimated.players[0].net(), actual.players[0].net());
            });
            assert_eq!(actual_nets.len(), 720);
            let average = actual_nets.iter().sum::<f64>() / actual_nets.len() as f64;
            if dealer_hit_soft_17 {
                assert!(
                    actual_nets.contains(&10.0)
                        && actual_nets.contains(&0.0)
                        && actual_nets.contains(&-10.0)
                );
            } else {
                assert_eq!(average, 10.0);
            }
            for estimate in estimates {
                assert!((estimate - average).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn conditional_settlement_falls_back_if_any_order_runs_out() {
        let rules = Rules {
            dealer_peek: true,
            allow_insurance: false,
            dealer_hit_soft_17: true,
            ..Rules::default()
        };
        // A two first makes soft 19. A six first demotes the ace; after
        // the two, the dealer still has to hit hard 15 on an empty stream.
        let incomplete = [10, 1, 10, 6, 6, 2];
        let complete = [10, 1, 10, 6, 2, 6];
        assert!(stand_round(&mut stream(&incomplete), &rules, false).is_err());
        let actual = stand_round(&mut stream(&complete), &rules, false).unwrap();
        let estimated = stand_round(&mut stream(&complete), &rules, true).unwrap();
        assert_eq!(actual.players[0].net(), 10.0);
        assert_eq!(estimated.conditional_net, Some(actual.players[0].net()));
        assert!(stand_round(&mut stream(&incomplete), &rules, true).is_err());
    }

    #[test]
    fn conditional_settlement_falls_back_on_a_shoe_that_recycles_discards() {
        let rules = Rules {
            num_decks: 1,
            penetration: 1.0,
            burn_cards: 46,
            dealer_peek: true,
            allow_insurance: false,
            ..Rules::default()
        };
        let rng = Xoshiro256PlusPlus::seed_from_u64(40);
        let mut actual_shoe = Shoe::new(ShoeOptions::classic(1, 1.0, 46), rng);
        let mut estimated_shoe = actual_shoe.clone();
        assert_eq!(actual_shoe.cards_remaining(), 6);
        let actual = stand_round(&mut actual_shoe, &rules, false).unwrap();
        let estimated = stand_round(&mut estimated_shoe, &rules, true).unwrap();
        assert_eq!(actual_shoe.mid_round_reshuffles, 1);
        assert_eq!(estimated_shoe.mid_round_reshuffles, 1);
        assert_eq!(
            estimated_shoe.remaining_rank_counts(),
            actual_shoe.remaining_rank_counts()
        );
        assert_eq!(estimated.dealer.ranks(), actual.dealer.ranks());
        assert_eq!(actual.players[0].net(), 10.0);
        assert_eq!(estimated.conditional_net, Some(actual.players[0].net()));
    }

    #[test]
    fn conditional_settlement_uses_realized_net_without_peek() {
        let rules = Rules {
            dealer_peek: false,
            ..Rules::default()
        };
        let cfg = RoundConfig {
            initial_bankroll: 100.0,
            conditional_settlement: true,
        };
        // The player hits to 21, but the dealer has a natural. Leave an
        // extra card so an empty shoe cannot trigger the fallback.
        let mut source = stream(&[10, 10, 6, 1, 5, 2]);
        let mut decider = ReplayDecider::new(
            &[10.0],
            &[Reply::Act(Action::Hit), Reply::Act(Action::Stand)],
        );
        let result = play_round(
            &mut source,
            &rules,
            &cfg,
            &mut decider,
            vec![PlayerRound::new(100.0)],
        )
        .unwrap();
        assert_eq!(result.players[0].hands[0].value(), 21);
        assert_eq!(result.players[0].net(), -10.0);
        assert_eq!(result.conditional_net, Some(-10.0));
    }

    #[test]
    fn conditional_settlement_checks_the_actual_shoe_mode() {
        // Rust callers can provide a source configured independently of Rules.
        let rules = Rules {
            dealer_peek: true,
            allow_insurance: false,
            ..Rules::default()
        };
        let mut options = ShoeOptions::classic(1, 0.75, 0);
        options.use_csm = true;
        let mut shoe = Shoe::new(options, Xoshiro256PlusPlus::seed_from_u64(0));
        let mut plain_shoe = shoe.clone();
        let actual = stand_round(&mut plain_shoe, &rules, false).unwrap();
        let estimated = stand_round(&mut shoe, &rules, true).unwrap();
        assert!(actual.dealer.len() > 2);
        assert_eq!(actual.players[0].net(), 10.0);
        assert_eq!(estimated.dealer.ranks(), actual.dealer.ranks());
        assert_eq!(estimated.conditional_net, Some(actual.players[0].net()));
    }

    #[test]
    fn conditional_settlement_prices_charlie_as_a_fixed_payout() {
        let rules = Rules {
            five_card_charlie: true,
            dealer_peek: true,
            ..Default::default()
        };
        let mut shoe = stream(&[2, 10, 10, 2, 8, 2, 2, 2, 2, 5, 8]);
        let config = RoundConfig {
            initial_bankroll: 100.0,
            conditional_settlement: true,
        };
        let answers = [
            Reply::Act(Action::Hit),
            Reply::Act(Action::Hit),
            Reply::Act(Action::Hit),
            Reply::Act(Action::Stand),
        ];
        let mut decider = ReplayDecider::new(&[10.0, 10.0], &answers);
        let result = play_round(
            &mut shoe,
            &rules,
            &config,
            &mut decider,
            vec![PlayerRound::new(100.0); 2],
        )
        .unwrap();
        assert_eq!(result.conditional_net, Some(10.0));
        assert_eq!(result.players[0].net(), 10.0);
        assert_eq!(result.players[1].net(), 10.0);
    }

    #[test]
    fn splitting_asks_about_each_hand_in_turn() {
        let mut t = table(&[
            8, 9, 8, 7, /* split draws */ 3, 2, /* hits */ 10, 10,
        ]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        assert!(ask(&step).valid.split);
        let step = t.step(Answer::Action(Action::Split)).unwrap();
        let a = ask(&step);
        assert_eq!(a.hand_index, 0);
        assert_eq!(a.players[0].hands, vec![vec![8, 3], vec![8, 2]]);

        let step = t.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(ask(&step).hand_index, 1);
        let step = t.step(Answer::Action(Action::Stand)).unwrap();
        assert_eq!(finished(&step).record.players[0].hands.len(), 2);
    }

    /// The machine is `Send` -- that is what lets `Session` drop
    /// `unsendable`, and what lets a Rust caller move a table onto
    /// another thread.
    #[test]
    fn the_machine_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<RoundMachine<Source>>();
        assert_send::<Step>();
        assert_send::<Answer>();
    }

    /// The `serde` feature is what makes a step storable, so the derives
    /// are exercised rather than merely compiled.
    #[cfg(feature = "serde")]
    #[test]
    fn steps_answers_and_rules_round_trip_through_serde() {
        let mut t = table(&[10, 9, 6, 8, 5]);
        let step = t.step(Answer::Bets(vec![10.0])).unwrap();
        let json = serde_json::to_string(&step).unwrap();
        let back: Step = serde_json::from_str(&json).unwrap();
        assert_eq!(ask(&back).players[0].hands, ask(&step).players[0].hands);
        assert_eq!(ask(&back).dealer_up, Rank::Nine);
        assert_eq!(ask(&back).valid, ask(&step).valid);

        let step = t.step(Answer::Action(Action::Stand)).unwrap();
        let back: Step = serde_json::from_str(&serde_json::to_string(&step).unwrap()).unwrap();
        // Stood on 16 against the dealer's 17.
        assert_eq!(finished(&back).record.players[0].net, -10.0);
        assert_eq!(finished(&back).money, finished(&step).money);

        for answer in [
            Answer::Bets(vec![10.0]),
            Answer::Insurance(true),
            Answer::Action(Action::Double),
        ] {
            let json = serde_json::to_string(&answer).unwrap();
            assert_eq!(serde_json::from_str::<Answer>(&json).unwrap(), answer);
        }

        // Rules serialize with `double_on` as its canonical string, and
        // a round trip preserves the digest -- which is the whole point
        // of storing them.
        let rules = Rules {
            num_decks: 6,
            double_on: DoubleOn::NineToEleven,
            ..Default::default()
        };
        let json = serde_json::to_string(&rules).unwrap();
        assert!(json.contains("\"double_on\":\"9-11\""));
        let back: Rules = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rules);
        assert_eq!(back.digest(), rules.digest());
    }
}
