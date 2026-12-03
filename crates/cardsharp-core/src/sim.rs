//! Batch simulation, and the Python entry points over it.
//!
//! The shard runner, the batch loop and the round records below are
//! native; `simulate_batch`, `simulate_paired`, `play_card_stream` and
//! `trace_shoe` are the PyO3 surface over them and compile only under the
//! `python` feature.

use crate::card::Rank;
use crate::counting::{Counter, CountingConfig};
use crate::round::{
    Decider, MartingaleConfig, PlayerRound, RoundConfig, RoundResult, TableDecider, play_round,
};
use crate::rules::Rules;
#[cfg(feature = "python")]
use crate::shoe::{CardStream, ShuffleStyle};
use crate::shoe::{DealSource, Shoe, ShoeOptions};
use crate::stats::SimStats;
use crate::strategy::{DEAL_CELLS, StrategyTable, deal_index};
use rand::SeedableRng;
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;

#[cfg(feature = "python")]
use pyo3::exceptions::{PyMemoryError, PyValueError};
#[cfg(feature = "python")]
use pyo3::prelude::*;
#[cfg(feature = "python")]
use pyo3::types::PyDict;

#[cfg(feature = "python")]
fn parse_table(table: &[u8], composition: Option<&[u8]>) -> PyResult<StrategyTable> {
    StrategyTable::from_bytes(table)
        .and_then(|table| match composition {
            Some(cells) => table.with_composition(cells),
            None => Ok(table),
        })
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

#[cfg(feature = "python")]
fn parse_stream(cards: &[u8]) -> PyResult<Vec<Rank>> {
    cards
        .iter()
        .map(|c| Rank::from_code(*c).map_err(|e| PyValueError::new_err(e.to_string())))
        .collect()
}

#[cfg(feature = "python")]
fn validate_conditional_settlement(enabled: bool, variants: &[&Rules]) -> PyResult<()> {
    if enabled
        && variants
            .iter()
            .any(|rules| !rules.supports_conditional_settlement())
    {
        return Err(PyValueError::new_err(
            "conditional_settlement requires dealer_peek=true and a non-CSM shoe",
        ));
    }
    Ok(())
}

#[cfg(feature = "python")]
fn parse_martingale(
    config: Option<(f64, Option<f64>)>,
    counting: bool,
    bankroll: f64,
    rules: &Rules,
) -> PyResult<Option<MartingaleConfig>> {
    let Some((initial_bet, max_bet_override)) = config else {
        return Ok(None);
    };
    if counting {
        return Err(PyValueError::new_err(
            "Martingale and counting cannot share a bet policy",
        ));
    }
    if !initial_bet.is_finite()
        || initial_bet < 0.0
        || max_bet_override.is_some_and(|cap| !cap.is_finite() || cap < 0.0)
    {
        return Err(PyValueError::new_err(
            "Martingale bets and caps must be finite and nonnegative",
        ));
    }
    if !bankroll.is_finite() || bankroll < rules.min_bet {
        return Err(PyValueError::new_err(
            "Martingale bankroll must cover the table minimum",
        ));
    }
    Ok(Some(MartingaleConfig {
        initial_bet,
        max_bet_override,
    }))
}

/// Rounds per shard. Each shard runs against its own freshly shuffled
/// shoe with a seed derived deterministically from the master seed, so a
/// batch's result is a pure function of (seed, n_rounds, config) -- the
/// thread count cannot change it. The fresh-shoe boundary every
/// SHARD_ROUNDS matches what multiprocess Python workers already did.
const SHARD_ROUNDS: u64 = 250_000;

/// SplitMix64: stable, explicit derivation of per-shard seeds from the
/// master seed (independent of any RNG crate internals).
pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Per-deal accumulator for the EV diagnostic: X = net / initial_bet
/// bucketed by the round's deal state (c1, c2, upcard) in solver card
/// values (Ace=1, ten-classes collapsed to 10). A flat 10x10x10 grid
/// indexed by ((lo-1)*10 + (hi-1))*10 + (up-1); only lo <= hi cells
/// ever populate. The Python side subtracts the solver's per-deal EV
/// from these raw X moments (the deal EV is a constant per cell, so
/// the d = X - Y moments derive exactly from the X moments).
#[derive(Clone)]
pub struct PerDealTable {
    cells: Vec<(u64, f64, f64)>, // (n, sum_x, sum_x2)
}

impl PerDealTable {
    fn new() -> Self {
        PerDealTable {
            cells: vec![(0, 0.0, 0.0); DEAL_CELLS],
        }
    }

    fn record(&mut self, c1: Rank, c2: Rank, up: Rank, x: f64) {
        let cell = &mut self.cells[deal_index(c1, c2, up)];
        cell.0 += 1;
        cell.1 += x;
        cell.2 += x * x;
    }

    /// The flat 10x10x10 grid of `(n, sum_x, sum_x2)` cells.
    pub fn cells(&self) -> &[(u64, f64, f64)] {
        &self.cells
    }

    /// Element-wise fold in shard order: float sums stay deterministic
    /// regardless of thread count, like SimStats::merge.
    fn merge(&mut self, other: &PerDealTable) {
        for (a, b) in self.cells.iter_mut().zip(&other.cells) {
            a.0 += b.0;
            a.1 += b.1;
            a.2 += b.2;
        }
    }
}

/// Batch-level round parameters: the shared RoundConfig plus the seat
/// layout and test hooks that `play_round` no longer owns (callers build
/// the seats; the decider answers insurance).
pub struct BatchCfg {
    pub round: RoundConfig,
    pub n_players: usize,
    pub always_insure: bool,
}

/// Fixed-size shards with explicitly derived seeds: the shard layout
/// depends only on (seed, n_rounds), never on the thread count. Shared
/// by the CPU batch runner and the GPU engine so both play the same
/// (rounds, shard_seed) sequence.
pub fn shard_layout(n_rounds: u64, seed: u64) -> Vec<(u64, u64)> {
    let mut seed_state = seed;
    let n_shards = n_rounds.div_ceil(SHARD_ROUNDS).max(1);
    (0..n_shards)
        .map(|i| {
            let rounds = if i == n_shards - 1 {
                n_rounds - i * SHARD_ROUNDS
            } else {
                SHARD_ROUNDS
            };
            (rounds, splitmix64(&mut seed_state))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn run_shard(
    rules: &Rules,
    table: &StrategyTable,
    batch: &BatchCfg,
    counting: Option<&CountingConfig>,
    shoe_options: &ShoeOptions,
    rounds: u64,
    shard_seed: u64,
    per_deal: bool,
) -> Result<(SimStats, Option<PerDealTable>), crate::shoe::OutOfCards> {
    run_shard_with_observations(
        rules,
        table,
        batch,
        counting,
        shoe_options,
        rounds,
        shard_seed,
        per_deal,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_shard_with_observations(
    rules: &Rules,
    table: &StrategyTable,
    batch: &BatchCfg,
    counting: Option<&CountingConfig>,
    shoe_options: &ShoeOptions,
    rounds: u64,
    shard_seed: u64,
    per_deal: bool,
    mut round_earnings: Option<&mut [f64]>,
    cv_deal_ev: Option<&[Option<f64>]>,
    martingale: Option<MartingaleConfig>,
) -> Result<(SimStats, Option<PerDealTable>), crate::shoe::OutOfCards> {
    let rng = Xoshiro256PlusPlus::seed_from_u64(shard_seed);
    let mut shoe = Shoe::new(shoe_options.clone(), rng);
    let mut stats = SimStats::new();
    let mut deals = per_deal.then(PerDealTable::new);
    // The count is per-shard, matching the per-worker count of the old
    // multiprocess Python runs (each shard starts a fresh shoe anyway).
    let mut decider = TableDecider::new(
        table,
        counting.map(|c| Counter::new(c.clone())),
        batch.always_insure,
    );
    if let Some(config) = martingale {
        decider = decider.with_martingale(config, batch.n_players);
    }
    for i in 0..rounds {
        let remaining_before = shoe.cards_remaining();
        let players: Vec<PlayerRound> = (0..batch.n_players)
            .map(|_| PlayerRound::new(batch.round.initial_bankroll))
            .collect();
        let result = play_round(&mut shoe, rules, &batch.round, &mut decider, players)?;
        decider.finish_round(remaining_before, shoe.cards_remaining());
        let earnings = round_earnings
            .as_deref_mut()
            .map(|values| &mut values[i as usize]);
        accumulate(&mut stats, &result, earnings, cv_deal_ev);
        if let Some(d) = deals.as_mut() {
            // per_deal requires n_players == 1, so the round net (or its
            // Rao-Blackwellized version) IS player 0's net.
            let player = &result.players[0];
            let x = result.conditional_net.unwrap_or_else(|| player.net()) / player.initial_bets;
            let (c1, c2) = result.first_cards[0];
            d.record(c1, c2, result.dealer.ranks()[0], x);
        }
    }
    Ok((stats, deals))
}

/// Simulate `n_rounds` of classic blackjack, sharded across threads.
/// Returns a dict shaped exactly like `SimulationStats.report()`,
/// consumable by `SimulationStats.from_dict`.
///
/// `threads` = 0 uses all available cores; any value yields bit-identical
/// results for a given seed (shards are self-contained and merged in
/// shard order). The GIL is released for the duration of the simulation.
///
/// With `per_deal=true` (single player only), the report additionally
/// carries a "per_deal" list of 1000 `(n, sum_x, sum_x2)` cells, X =
/// net/initial_bet bucketed by (c1, c2, upcard) in solver card values,
/// indexed `((lo-1)*10 + (hi-1))*10 + (up-1)` -- the raw material of the
/// per-deal EV diagnostic (cardsharp/tools/deal_ev_diagnostic.py).
/// With `collect_earnings=true`, "round_earnings" contains each round's
/// realized net across all seats, in shard and round order.
/// An optional `composition_table` supplies first decisions keyed by deal
/// on the same 1000-cell grid. Missing cells contain 255.
/// An optional `cv_deal_ev` of 1000 solver EVs tracks one bet-weighted
/// control-variate observation per round, including at multi-seat tables.
/// `martingale` supplies (opening bet, optional wager cap) and plays one
/// continuous table so betting progression carries across the full batch.
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (rules, table, n_rounds, seed, n_players = 1, initial_bankroll = 1000.0, always_insure = false, threads = 0, counting = None, shuffle_type = "perfect", shuffle_count = None, conditional_settlement = false, per_deal = false, collect_earnings = false, composition_table = None, cv_deal_ev = None, martingale = None))]
#[allow(clippy::too_many_arguments)]
pub fn simulate_batch<'py>(
    py: Python<'py>,
    rules: PyRef<'py, Rules>,
    table: &[u8],
    n_rounds: u64,
    seed: u64,
    n_players: usize,
    initial_bankroll: f64,
    always_insure: bool,
    threads: usize,
    counting: Option<PyRef<'py, CountingConfig>>,
    shuffle_type: &str,
    shuffle_count: Option<u32>,
    conditional_settlement: bool,
    per_deal: bool,
    collect_earnings: bool,
    composition_table: Option<&[u8]>,
    cv_deal_ev: Option<Vec<Option<f64>>>,
    martingale: Option<(f64, Option<f64>)>,
) -> PyResult<Bound<'py, PyDict>> {
    if n_players < 1 {
        return Err(PyValueError::new_err("n_players must be at least 1"));
    }
    if per_deal && n_players != 1 {
        return Err(PyValueError::new_err(
            "per_deal requires n_players=1: the deal key is a single \
             player's first two cards plus the dealer upcard",
        ));
    }
    if let Some(cells) = &cv_deal_ev
        && (cells.len() != DEAL_CELLS || cells.iter().flatten().any(|ev| !ev.is_finite()))
    {
        return Err(PyValueError::new_err(format!(
            "cv_deal_ev must contain {DEAL_CELLS} finite EVs or None entries"
        )));
    }
    validate_conditional_settlement(conditional_settlement, &[&rules])?;
    let martingale = parse_martingale(martingale, counting.is_some(), initial_bankroll, &rules)?;
    let table = parse_table(table, composition_table)?;
    let rules: Rules = rules.clone();
    let counting: Option<CountingConfig> = counting.map(|c| c.clone());
    let shoe_options = ShoeOptions {
        num_decks: rules.num_decks,
        penetration: rules.penetration,
        burn_cards: rules.burn_cards,
        use_csm: rules.use_csm,
        shuffle_style: ShuffleStyle::from_name(shuffle_type).map_err(PyValueError::new_err)?,
        shuffle_count,
    };
    let batch = BatchCfg {
        round: RoundConfig {
            initial_bankroll,
            conditional_settlement,
        },
        n_players,
        always_insure,
    };

    let mut round_earnings = if collect_earnings {
        let len = usize::try_from(n_rounds).map_err(|e| PyMemoryError::new_err(e.to_string()))?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(len)
            .map_err(|e| PyMemoryError::new_err(e.to_string()))?;
        values.resize(len, 0.0);
        Some(values)
    } else {
        None
    };
    let (stats, deals) = py
        .detach(|| {
            run_batch_cpu_with_observations(
                &rules,
                &table,
                &batch,
                counting.as_ref(),
                &shoe_options,
                n_rounds,
                seed,
                threads,
                per_deal,
                round_earnings.as_deref_mut(),
                cv_deal_ev.as_deref(),
                martingale,
            )
        })
        .map_err(|e| PyValueError::new_err(e.to_string()))?;

    let out = stats.to_dict(py)?;
    if let Some(d) = deals {
        out.set_item("per_deal", d.cells)?;
    }
    if let Some(earnings) = round_earnings {
        out.set_item("round_earnings", earnings)?;
    }
    Ok(out)
}

/// Run a CPU batch without collecting a per-round earnings series.
#[allow(clippy::too_many_arguments)]
pub fn run_batch_cpu(
    rules: &Rules,
    table: &StrategyTable,
    batch: &BatchCfg,
    counting: Option<&CountingConfig>,
    shoe_options: &ShoeOptions,
    n_rounds: u64,
    seed: u64,
    threads: usize,
    per_deal: bool,
) -> Result<(SimStats, Option<PerDealTable>), crate::shoe::OutOfCards> {
    run_batch_cpu_with_observations(
        rules,
        table,
        batch,
        counting,
        shoe_options,
        n_rounds,
        seed,
        threads,
        per_deal,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_batch_cpu_with_observations(
    rules: &Rules,
    table: &StrategyTable,
    batch: &BatchCfg,
    counting: Option<&CountingConfig>,
    shoe_options: &ShoeOptions,
    n_rounds: u64,
    seed: u64,
    threads: usize,
    per_deal: bool,
    round_earnings: Option<&mut [f64]>,
    cv_deal_ev: Option<&[Option<f64>]>,
    martingale: Option<MartingaleConfig>,
) -> Result<(SimStats, Option<PerDealTable>), crate::shoe::OutOfCards> {
    if martingale.is_some() {
        // Each wager depends on the last realized result. Keep a single
        // table and the first shard's seed, independently of thread count.
        let mut seed_state = seed;
        return run_shard_with_observations(
            rules,
            table,
            batch,
            counting,
            shoe_options,
            n_rounds,
            splitmix64(&mut seed_state),
            per_deal,
            round_earnings,
            cv_deal_ev,
            martingale,
        );
    }
    let shards = shard_layout(n_rounds, seed);
    type ShardOut = (SimStats, Option<PerDealTable>);
    let run_all = || -> Result<Vec<ShardOut>, crate::shoe::OutOfCards> {
        let run = |&(rounds, shard_seed): &(u64, u64), earnings| {
            run_shard_with_observations(
                rules,
                table,
                batch,
                counting,
                shoe_options,
                rounds,
                shard_seed,
                per_deal,
                earnings,
                cv_deal_ev,
                None,
            )
        };
        if let Some(earnings) = round_earnings.filter(|values| !values.is_empty()) {
            // Each shard writes to its own slice in simulation order.
            shards
                .par_iter()
                .zip_eq(earnings.par_chunks_mut(SHARD_ROUNDS as usize))
                .map(|(shard, earnings)| run(shard, Some(earnings)))
                .collect()
        } else {
            shards.par_iter().map(|shard| run(shard, None)).collect()
        }
    };
    let shard_stats = if threads == 0 {
        run_all()?
    } else {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("failed to build thread pool")
            .install(run_all)?
    };
    // Deterministic ordered fold (par_iter + collect preserves shard
    // order).
    let mut total = SimStats::new();
    let mut total_deals = per_deal.then(PerDealTable::new);
    for (s, d) in &shard_stats {
        total.merge(s);
        if let (Some(td), Some(d)) = (total_deals.as_mut(), d.as_ref()) {
            td.merge(d);
        }
    }
    Ok((total, total_deals))
}

fn accumulate(
    stats: &mut SimStats,
    result: &RoundResult,
    earnings: Option<&mut f64>,
    cv_deal_ev: Option<&[Option<f64>]>,
) {
    let winners: Vec<_> = result.players.iter().map(|p| p.winners.clone()).collect();
    stats.count_round(&winners);

    // Win/loss/draw counts above stay REALIZED; the financial estimator
    // uses the Rao-Blackwellized net when conditional settlement is on.
    let realized_net = || result.players.iter().map(PlayerRound::net).sum();
    let net = if let Some(earnings) = earnings {
        *earnings = realized_net();
        result.conditional_net.unwrap_or(*earnings)
    } else {
        result.conditional_net.unwrap_or_else(realized_net)
    };
    let initial: f64 = result.players.iter().map(|p| p.initial_bets).sum();
    let total: f64 = result.players.iter().map(|p| p.total_bets).sum();
    if initial > 0.0 {
        stats.record_round(net, initial, total);
        if let Some(cells) = cv_deal_ev {
            stats
                .cv
                .record(net / initial, weighted_deal_ev(result, cells));
        }
    }
}

fn weighted_deal_ev(result: &RoundResult, cells: &[Option<f64>]) -> f64 {
    let up = result.dealer.ranks()[0];
    let mut weighted_ev = 0.0;
    let mut known_bets = 0.0;
    for (player, &(first, second)) in result.players.iter().zip(&result.first_cards) {
        let bet = player.initial_bets;
        if bet != 0.0
            && let Some(ev) = cells[deal_index(first, second, up)]
        {
            weighted_ev += ev * bet;
            known_bets += bet;
        }
    }
    if known_bets > 0.0 {
        weighted_ev / known_bets
    } else {
        0.0
    }
}

/// One player's view of a completed round, for parity testing.
#[cfg_attr(feature = "python", pyclass(get_all))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub struct PlayerRecord {
    /// Final hands as rank codes (Ace=1 .. King=13), in play order.
    /// Stored as u32 so PyO3 renders them as lists of ints (Vec<u8>
    /// would convert to Python bytes).
    pub hands: Vec<Vec<u32>>,
    /// Resolved actions per hand, as `Action.value` strings -- the same
    /// thing the reference engine's `action_history` records.
    pub actions: Vec<Vec<String>>,
    /// Per-hand outcomes: "player" / "dealer" / "draw".
    pub winners: Vec<String>,
    /// The first two cards as dealt (rank codes), before any split or
    /// hit reshapes the hands -- the player's half of the deal key.
    pub first_cards: Vec<u32>,
    /// Per-hand bets as they stand after payouts (paid hands are zeroed).
    pub bets: Vec<f64>,
    pub original_bets: Vec<f64>,
    pub net: f64,
    pub initial_bet: f64,
    pub total_bet: f64,
    pub blackjack: bool,
    pub money: f64,
}

#[cfg_attr(feature = "python", pyclass(get_all))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone)]
pub struct RoundRecord {
    pub players: Vec<PlayerRecord>,
    /// Dealer's final hand as rank codes; index 0 is the upcard.
    pub dealer_cards: Vec<u32>,
    /// Cards consumed from the stream by this round.
    pub cards_consumed: u32,
    /// Rao-Blackwellized round net when conditional settlement is on.
    pub conditional_net: Option<f64>,
}

/// Play rounds from a fixed injected card sequence (no shuffling, ever)
/// and return a full record of every completed round. Stops cleanly when
/// the stream cannot finish another round; the partial round is discarded.
/// Conditional settlement requires dealer peek and a ruleset with CSM disabled.
///
/// The parity suite feeds the same sequence to the Python engine via a
/// pre-loaded `Shoe` and asserts the records match.
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (rules, table, cards, n_players = 1, initial_bankroll = 1000.0, always_insure = false, max_rounds = None, counting = None, conditional_settlement = false, composition_table = None, martingale = None))]
#[allow(clippy::too_many_arguments)]
pub fn play_card_stream(
    rules: PyRef<'_, Rules>,
    table: &[u8],
    cards: Vec<u8>,
    n_players: usize,
    initial_bankroll: f64,
    always_insure: bool,
    max_rounds: Option<u64>,
    counting: Option<PyRef<'_, CountingConfig>>,
    conditional_settlement: bool,
    composition_table: Option<&[u8]>,
    martingale: Option<(f64, Option<f64>)>,
) -> PyResult<Vec<RoundRecord>> {
    if n_players < 1 {
        return Err(PyValueError::new_err("n_players must be at least 1"));
    }
    validate_conditional_settlement(conditional_settlement, &[&rules])?;
    let martingale = parse_martingale(martingale, counting.is_some(), initial_bankroll, &rules)?;
    let table = parse_table(table, composition_table)?;
    let rules: Rules = rules.clone();
    let cfg = RoundConfig {
        initial_bankroll,
        conditional_settlement,
    };

    let mut stream = CardStream::new(parse_stream(&cards)?);
    let mut decider = TableDecider::new(
        &table,
        counting.map(|c| Counter::new(c.clone())),
        always_insure,
    );
    if let Some(config) = martingale {
        decider = decider.with_martingale(config, n_players);
    }
    let mut records = Vec::new();

    loop {
        if let Some(max) = max_rounds
            && records.len() as u64 >= max
        {
            break;
        }
        let before = stream.consumed();
        let remaining_before = stream.cards_remaining();
        let players: Vec<PlayerRound> = (0..n_players)
            .map(|_| PlayerRound::new(initial_bankroll))
            .collect();
        match play_round(&mut stream, &rules, &cfg, &mut decider, players) {
            Ok(result) => {
                decider.finish_round(remaining_before, stream.cards_remaining());
                let consumed = (stream.consumed() - before) as u32;
                records.push(make_record(result, consumed));
            }
            Err(_) => break, // stream exhausted mid-round: discard partial
        }
    }
    Ok(records)
}

/// Test support for the parity suite: drive a shoe through rounds of fixed
/// consumption and report when shuffles happen.
///
/// Shuffle timing depends only on card COUNTS (penetration crossings and
/// exhaustion), never on card values, so these epochs are directly
/// comparable with the Python shoe's despite the different RNGs. Returns,
/// per round, the cumulative (shuffles_before_dealing, mid_round_reshuffles
/// _after_dealing) counters; the construction shuffle is excluded.
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (num_decks, penetration, burn_cards, deals_per_round, seed = 0))]
pub fn trace_shoe(
    num_decks: u32,
    penetration: f64,
    burn_cards: u32,
    deals_per_round: Vec<u32>,
    seed: u64,
) -> PyResult<Vec<(u64, u64)>> {
    let rng = Xoshiro256PlusPlus::seed_from_u64(seed);
    let mut shoe = Shoe::new(
        ShoeOptions::classic(num_decks, penetration, burn_cards),
        rng,
    );
    shoe.reset_counters();

    let mut trace = Vec::with_capacity(deals_per_round.len());
    for deals in deals_per_round {
        shoe.begin_round();
        let shuffles_before = shoe.shuffles;
        for _ in 0..deals {
            shoe.deal()
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
        }
        shoe.end_round();
        trace.push((shuffles_before, shoe.mid_round_reshuffles));
    }
    Ok(trace)
}

pub fn make_record(result: RoundResult, cards_consumed: u32) -> RoundRecord {
    let players = result
        .players
        .iter()
        .enumerate()
        .map(|(i, p)| PlayerRecord {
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
            winners: p.winners.iter().map(|w| w.as_str().to_string()).collect(),
            first_cards: {
                let (a, b) = result.first_cards[i];
                vec![a.code() as u32, b.code() as u32]
            },
            bets: p.bets.clone(),
            original_bets: p.original_bets.clone(),
            net: p.net(),
            initial_bet: p.initial_bets,
            total_bet: p.total_bets,
            blackjack: p.blackjack,
            money: p.money,
        })
        .collect();

    RoundRecord {
        players,
        dealer_cards: result
            .dealer
            .ranks()
            .iter()
            .map(|r| r.code() as u32)
            .collect(),
        cards_consumed,
        conditional_net: result.conditional_net,
    }
}

/// Paired moments for the difference between two rule sets.
#[cfg(feature = "python")]
#[derive(Default, Clone)]
struct PairedDiff {
    diff_n: u64,
    diff_mean: f64,
    diff_m2: f64,
}

#[cfg(feature = "python")]
impl PairedDiff {
    fn record_diff(&mut self, diff: f64) {
        self.diff_n += 1;
        let delta = diff - self.diff_mean;
        self.diff_mean += delta / self.diff_n as f64;
        self.diff_m2 += delta * (diff - self.diff_mean);
    }

    /// Chan merge in shard order, keeping results thread-count invariant.
    fn merge(&mut self, other: &Self) {
        let n_a = self.diff_n;
        let n_b = other.diff_n;
        if n_b == 0 {
            return;
        }
        if n_a == 0 {
            self.diff_n = other.diff_n;
            self.diff_mean = other.diff_mean;
            self.diff_m2 = other.diff_m2;
            return;
        }
        let n = n_a + n_b;
        let (fa, fb, fn_) = (n_a as f64, n_b as f64, n as f64);
        let d = other.diff_mean - self.diff_mean;
        self.diff_m2 = self.diff_m2 + other.diff_m2 + d * d * fa * fb / fn_;
        self.diff_mean += d * fb / fn_;
        self.diff_n = n;
    }
}

#[cfg(feature = "python")]
struct ComparisonStats {
    reports: Vec<SimStats>,
    pairs: Vec<PairedDiff>,
}

#[cfg(feature = "python")]
impl ComparisonStats {
    fn new(n: usize, pair_count: usize) -> Self {
        Self {
            reports: vec![SimStats::new(); n],
            pairs: vec![PairedDiff::default(); pair_count],
        }
    }

    fn merge(&mut self, other: &Self) {
        for (total, shard) in self.reports.iter_mut().zip(&other.reports) {
            total.merge(shard);
        }
        for (total, shard) in self.pairs.iter_mut().zip(&other.pairs) {
            total.merge(shard);
        }
    }
}

#[cfg(feature = "python")]
fn run_comparison_shard(
    variants: &[(Rules, StrategyTable)],
    pairs: &[(usize, usize)],
    batch: &BatchCfg,
    rounds: u64,
    shard_seed: u64,
) -> Result<ComparisonStats, crate::shoe::OutOfCards> {
    let mut stats = ComparisonStats::new(variants.len(), pairs.len());
    let mut seed_state = shard_seed;
    let mut round_he = vec![0.0; variants.len()];

    for _ in 0..rounds {
        // Every variant starts from the same seed. With the same shoe
        // settings this produces the same start-of-round deck ordering.
        let round_seed = splitmix64(&mut seed_state);
        for ((rules, table), (report, he)) in variants
            .iter()
            .zip(stats.reports.iter_mut().zip(&mut round_he))
        {
            let rng = Xoshiro256PlusPlus::seed_from_u64(round_seed);
            let mut shoe = Shoe::new(
                ShoeOptions::classic(rules.num_decks, rules.penetration, rules.burn_cards),
                rng,
            );
            let mut decider = TableDecider::new(table, None, false);
            let players: Vec<PlayerRound> = (0..batch.n_players)
                .map(|_| PlayerRound::new(batch.round.initial_bankroll))
                .collect();
            let result = play_round(&mut shoe, rules, &batch.round, &mut decider, players)?;
            let net: f64 = result
                .conditional_net
                .unwrap_or_else(|| result.players.iter().map(|p| p.net()).sum());
            let initial: f64 = result.players.iter().map(|p| p.initial_bets).sum();
            let total: f64 = result.players.iter().map(|p| p.total_bets).sum();
            let winners: Vec<_> = result.players.iter().map(|p| p.winners.clone()).collect();
            report.count_round(&winners);
            if initial > 0.0 {
                report.record_round(net, initial, total);
            }
            *he = if initial > 0.0 { -net / initial } else { 0.0 };
        }
        for (diff, &(a, b)) in stats.pairs.iter_mut().zip(pairs) {
            diff.record_diff(round_he[a] - round_he[b]);
        }
    }
    Ok(stats)
}

#[cfg(feature = "python")]
fn run_comparison(
    py: Python<'_>,
    variants: &[(Rules, StrategyTable)],
    batch: &BatchCfg,
    n_rounds: u64,
    seed: u64,
    threads: usize,
) -> PyResult<ComparisonStats> {
    if batch.n_players < 1 {
        return Err(PyValueError::new_err("n_players must be at least 1"));
    }
    if variants.len() < 2 {
        return Err(PyValueError::new_err(
            "comparison requires at least two rule sets",
        ));
    }
    let rules: Vec<_> = variants.iter().map(|(rules, _)| rules).collect();
    validate_conditional_settlement(batch.round.conditional_settlement, &rules)?;
    let pairs: Vec<_> = (0..variants.len())
        .flat_map(|a| (a + 1..variants.len()).map(move |b| (a, b)))
        .collect();
    let shards = shard_layout(n_rounds, seed);

    py.detach(|| -> Result<ComparisonStats, crate::shoe::OutOfCards> {
        let run_all = || -> Result<Vec<ComparisonStats>, crate::shoe::OutOfCards> {
            shards
                .par_iter()
                .map(|&(rounds, shard_seed)| {
                    run_comparison_shard(variants, &pairs, batch, rounds, shard_seed)
                })
                .collect()
        };
        let shard_stats = if threads == 0 {
            run_all()?
        } else {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("failed to build thread pool")
                .install(run_all)?
        };
        let mut total = ComparisonStats::new(variants.len(), pairs.len());
        for shard in &shard_stats {
            total.merge(shard);
        }
        Ok(total)
    })
    .map_err(|e| PyValueError::new_err(e.to_string()))
}

/// Compare two rule variants using fresh shoes with the same seed per round.
/// Matching shoe settings give both variants the same initial deck order.
/// Returns per-variant reports and paired-difference moments, all invariant
/// to the thread count.
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (rules_a, table_a, rules_b, table_b, n_rounds, seed, n_players = 1, initial_bankroll = 10_000_000.0, threads = 0, conditional_settlement = false, composition_table_a = None, composition_table_b = None))]
#[allow(clippy::too_many_arguments)]
pub fn simulate_paired<'py>(
    py: Python<'py>,
    rules_a: PyRef<'py, Rules>,
    table_a: &[u8],
    rules_b: PyRef<'py, Rules>,
    table_b: &[u8],
    n_rounds: u64,
    seed: u64,
    n_players: usize,
    initial_bankroll: f64,
    threads: usize,
    conditional_settlement: bool,
    composition_table_a: Option<&[u8]>,
    composition_table_b: Option<&[u8]>,
) -> PyResult<Bound<'py, PyDict>> {
    let variants = [
        (rules_a.clone(), parse_table(table_a, composition_table_a)?),
        (rules_b.clone(), parse_table(table_b, composition_table_b)?),
    ];
    let batch = comparison_batch(n_players, initial_bankroll, conditional_settlement);
    let stats = run_comparison(py, &variants, &batch, n_rounds, seed, threads)?;
    let diff = &stats.pairs[0];

    let out = PyDict::new(py);
    out.set_item("a", stats.reports[0].to_dict(py)?)?;
    out.set_item("b", stats.reports[1].to_dict(py)?)?;
    out.set_item("diff_n", diff.diff_n)?;
    out.set_item("diff_mean", diff.diff_mean)?;
    out.set_item("diff_M2", diff.diff_m2)?;
    Ok(out)
}

#[cfg(feature = "python")]
fn comparison_batch(
    n_players: usize,
    initial_bankroll: f64,
    conditional_settlement: bool,
) -> BatchCfg {
    BatchCfg {
        round: RoundConfig {
            initial_bankroll,
            conditional_settlement,
        },
        n_players,
        always_insure: false,
    }
}

#[cfg(feature = "python")]
type PyComparisonVariant = (Py<Rules>, Vec<u8>, Option<Vec<u8>>);

/// Compare ordered (rules, strategy table, optional composition table) variants.
/// Pair moments are returned in order (0,1), (0,2), ..., (1,2), and so on.
#[cfg(feature = "python")]
#[pyfunction]
#[pyo3(signature = (variants, n_rounds, seed, n_players = 1, initial_bankroll = 10_000_000.0, threads = 0, conditional_settlement = false))]
#[allow(clippy::too_many_arguments)]
pub fn simulate_rule_comparison<'py>(
    py: Python<'py>,
    variants: Vec<PyComparisonVariant>,
    n_rounds: u64,
    seed: u64,
    n_players: usize,
    initial_bankroll: f64,
    threads: usize,
    conditional_settlement: bool,
) -> PyResult<Bound<'py, PyDict>> {
    let variants = variants
        .into_iter()
        .map(|(rules, table, composition)| {
            Ok((
                rules.borrow(py).clone(),
                parse_table(&table, composition.as_deref())?,
            ))
        })
        .collect::<PyResult<Vec<_>>>()?;
    let batch = comparison_batch(n_players, initial_bankroll, conditional_settlement);
    let stats = run_comparison(py, &variants, &batch, n_rounds, seed, threads)?;
    let reports = stats
        .reports
        .iter()
        .map(|report| report.to_dict(py))
        .collect::<PyResult<Vec<_>>>()?;
    let pairs: Vec<_> = stats
        .pairs
        .iter()
        .map(|diff| (diff.diff_n, diff.diff_mean, diff.diff_m2))
        .collect();
    let out = PyDict::new(py);
    out.set_item("reports", reports)?;
    out.set_item("pairs", pairs)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::round::DecisionPhase;
    use crate::shoe::CardStream;
    use crate::strategy::{Action, ValidActions};

    struct UnequalBets;

    impl Decider for UnequalBets {
        fn bet(&mut self, seat: usize, _: &Rules, _: f64) -> f64 {
            [10.0, 30.0][seat]
        }

        fn wants_insurance(&mut self, _: usize, _: &[PlayerRound], _: Rank) -> bool {
            false
        }

        fn decide(
            &mut self,
            seat: usize,
            _: usize,
            _: DecisionPhase,
            players: &[PlayerRound],
            _: Rank,
            valid: &ValidActions,
        ) -> Action {
            if players[seat].hands[0].value() == 11 && valid.double {
                Action::Double
            } else {
                Action::Stand
            }
        }
    }

    #[test]
    fn multi_seat_cv_uses_opening_bets_and_one_observation_per_round() {
        use Rank::{Eight, Five, Nine, Seven, Six, Ten};

        let rules = Rules::default();
        let cfg = RoundConfig {
            initial_bankroll: 100.0,
            conditional_settlement: false,
        };
        let mut cells = [None; DEAL_CELLS];
        cells[deal_index(Five, Six, Ten)] = Some(0.5);
        cells[deal_index(Ten, Seven, Ten)] = Some(-0.5);
        cells[deal_index(Ten, Nine, Ten)] = Some(0.5);

        let mut stats = SimStats::new();
        for (cards, net, expected_y) in [
            (vec![Five, Ten, Ten, Six, Seven, Eight, Nine], -10.0, -0.25),
            (vec![Ten, Ten, Ten, Seven, Nine, Eight], 20.0, 0.25),
            (vec![Ten, Ten, Ten, Eight, Nine, Eight], 30.0, 0.5),
        ] {
            // The first deal doubles seat 0. The last deal omits seat
            // 0's prediction, so only seat 1's wager contributes to Y.
            let result = play_round(
                &mut CardStream::new(cards),
                &rules,
                &cfg,
                &mut UnequalBets,
                vec![PlayerRound::new(100.0), PlayerRound::new(100.0)],
            )
            .unwrap();
            assert_eq!(weighted_deal_ev(&result, &cells), expected_y);
            let mut earnings = 0.0;
            accumulate(&mut stats, &result, Some(&mut earnings), Some(&cells));
            assert_eq!(earnings, net);
        }
        assert_eq!(stats.bet_sum, 120.0);
        assert_eq!(stats.total_bet_sum, 130.0);
        assert_eq!(stats.cv.n, 3);
        assert!((stats.cv.x_mean - 1.0 / 3.0).abs() < 1e-12);
        assert!((stats.cv.y_mean - 1.0 / 6.0).abs() < 1e-12);
        assert!((stats.cv.x_m2 - 13.0 / 24.0).abs() < 1e-12);
        assert!((stats.cv.y_m2 - 7.0 / 24.0).abs() < 1e-12);
        assert!((stats.cv.xy_c - 19.0 / 48.0).abs() < 1e-12);
    }
}
