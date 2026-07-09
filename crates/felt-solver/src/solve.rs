//! Core solving logic: builds the ADR-003 tree_config_version=1 tree for a
//! `Spot`, enforces the memory budget, runs the solver, and shapes the result
//! into the contract's `Solution`.

use std::str::FromStr;

use postflop_solver::{
    card_from_str, flop_from_str, solve as run_cfr, Action, BetSizeOptions, BoardState, CardConfig,
    PostFlopGame, Range, TreeConfig,
};
use serde::{Deserialize, Serialize};

use crate::ranges::{AGGRESSOR_RANGE, DEFENDER_RANGE};
use crate::spot::Spot;

/// tree_config_version=1 (ADR-003): one raise size, raise cap enforced
/// naturally by NLHE stack depth (see README "Raise cap" note), compression on.
const RAISE_SIZE: &str = "2.6x";

/// 1 bb == 100 chips. Chosen for integer-chip precision headroom; EVs are
/// converted back to bb (dividing by this) before they leave this module.
const CHIPS_PER_BB: f64 = 100.0;

/// Target exploitability: <= 0.3% of pot, capped at 1000 iterations (ADR-003 / brief).
const TARGET_EXPLOITABILITY_PCT_POT: f32 = 0.3;
const MAX_ITERATIONS: u32 = 1000;

pub const SOLVER_VERSION: &str =
    "postflop-solver@9d1509fe5077d019825f833eed04b16d342dfda1+felt-patches-1";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Solution {
    pub key: String,
    pub tree_config_version: u32,
    pub solver_version: String,
    pub exploitability_pct_pot: f64,
    pub actions: Vec<String>,
    pub strategy: std::collections::BTreeMap<String, Vec<f64>>,
    pub evs_bb: std::collections::BTreeMap<String, Vec<f64>>,
}

#[derive(Debug)]
pub enum SolveError {
    /// The Spot's line couldn't be walked against the built tree (grammar was
    /// valid per the contract but doesn't correspond to a real node - e.g.
    /// action not available at that point in this tree version).
    UnplayableLine(String),
    /// Tree construction/measurement fits, but exceeds the memory budget.
    OverBudget {
        measured_bytes: u64,
        budget_bytes: u64,
    },
    /// An internal solver invariant failed (should not happen for valid
    /// inputs; surfaced rather than panicking the request handler).
    Internal(String),
}

impl std::fmt::Display for SolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SolveError::UnplayableLine(msg) => write!(f, "unplayable line: {msg}"),
            SolveError::OverBudget {
                measured_bytes,
                budget_bytes,
            } => write!(
                f,
                "solve requires {measured_bytes} bytes (compressed), exceeding budget of {budget_bytes} bytes"
            ),
            SolveError::Internal(msg) => write!(f, "internal solver error: {msg}"),
        }
    }
}

impl std::error::Error for SolveError {}

/// Builds the tree_config_version=1 `TreeConfig` for a given root street.
fn build_tree_config(initial_state: BoardState, effective_stack_bb: i64) -> TreeConfig {
    // Starting pot is a placeholder scale; only pot-relative bet sizes and
    // the resulting bb-normalized EVs matter, not the absolute chip count.
    let starting_pot = 2 * CHIPS_PER_BB as i32; // arbitrary 2bb reference pot
    let effective_stack = (effective_stack_bb as f64 * CHIPS_PER_BB) as i32;

    let flop_bets = BetSizeOptions::try_from(("33%, 66%, a", RAISE_SIZE))
        .expect("static bet size string is valid");
    let turn_river_bets =
        BetSizeOptions::try_from(("66%, a", RAISE_SIZE)).expect("static bet size string is valid");

    TreeConfig {
        initial_state,
        starting_pot,
        effective_stack,
        rake_rate: 0.0,
        rake_cap: 0.0,
        flop_bet_sizes: [flop_bets.clone(), flop_bets],
        turn_bet_sizes: [turn_river_bets.clone(), turn_river_bets.clone()],
        river_bet_sizes: [turn_river_bets.clone(), turn_river_bets],
        turn_donk_sizes: None,
        river_donk_sizes: None,
        add_allin_threshold: 0.0,
        force_allin_threshold: 0.0,
        merging_threshold: 0.0,
    }
}

/// tree_config_version=1's fallback: drop the 33% flop bet, keeping {66%, all-in}.
/// Only meaningful when `initial_state == Flop`; used when the full menu would
/// exceed the memory budget (ADR-003 step 4).
fn build_tree_config_fallback(initial_state: BoardState, effective_stack_bb: i64) -> TreeConfig {
    let mut config = build_tree_config(initial_state, effective_stack_bb);
    let turn_river_bets =
        BetSizeOptions::try_from(("66%, a", RAISE_SIZE)).expect("static bet size string is valid");
    config.flop_bet_sizes = [turn_river_bets.clone(), turn_river_bets];
    config
}

/// Determines the root board state from a Spot's `board` field: flop-rooted
/// for a 3-card board, turn-rooted for 4, river-rooted for 5.
fn root_state_for_board(board: &str) -> Result<BoardState, String> {
    let num_cards = board.chars().count() / 2;
    match num_cards {
        3 => Ok(BoardState::Flop),
        4 => Ok(BoardState::Turn),
        5 => Ok(BoardState::River),
        n => Err(format!("board has {n} cards, expected 3-5")),
    }
}

fn parse_card_config(spot: &Spot) -> Result<CardConfig, String> {
    let chars: Vec<char> = spot.board.chars().collect();
    let card_at = |i: usize| -> Result<String, String> {
        Ok(format!("{}{}", chars[2 * i], chars[2 * i + 1]))
    };

    let flop_str = format!("{}{}{}", card_at(0)?, card_at(1)?, card_at(2)?);
    let flop = flop_from_str(&flop_str)?;

    let num_cards = chars.len() / 2;
    let turn = if num_cards >= 4 {
        card_from_str(&card_at(3)?)?
    } else {
        postflop_solver::NOT_DEALT
    };
    let river = if num_cards >= 5 {
        card_from_str(&card_at(4)?)?
    } else {
        postflop_solver::NOT_DEALT
    };

    let aggressor: Range = Range::from_str(AGGRESSOR_RANGE)?;
    let defender: Range = Range::from_str(DEFENDER_RANGE)?;

    Ok(CardConfig {
        // Index 0 = OOP, 1 = IP by postflop-solver convention. v1 placeholder
        // ranges: we don't yet model position-relative OOP/IP assignment
        // beyond "aggressor" (index 0) vs "defender" (index 1) - documented
        // approximation, see README.
        range: [aggressor, defender],
        flop,
        turn,
        river,
    })
}

/// Maps a single `line` token (`x`, `bNN`, `c`, `r`, `f`) to an index into
/// `available_actions` at the current node.
///
/// `pot` is the actual pot (`PostFlopGame::current_pot()`) at the node these
/// `available` actions were fetched from, and `prev_amount` is the amount
/// already committed by the player *not* to act (i.e. what a `Call` here
/// would match - `0` if nobody has bet yet this round). Both are required to
/// correctly interpret `bNN`'s "NN% of pot" against `Bet`/`Raise`/`AllIn`
/// chip amounts instead of guessing from array position (see
/// `bet_size_pct`/`raise_increment_pct`).
fn resolve_token(
    token: &str,
    available: &[Action],
    pot: i32,
    prev_amount: i32,
) -> Result<usize, SolveError> {
    match token {
        "x" => available
            .iter()
            .position(|a| matches!(a, Action::Check))
            .ok_or_else(|| SolveError::UnplayableLine("no check action available".to_string())),
        "c" => available
            .iter()
            .position(|a| matches!(a, Action::Call))
            .ok_or_else(|| SolveError::UnplayableLine("no call action available".to_string())),
        "f" => available
            .iter()
            .position(|a| matches!(a, Action::Fold))
            .ok_or_else(|| SolveError::UnplayableLine("no fold action available".to_string())),
        "r" => {
            // tree_config_version=1 has exactly one non-all-in raise size, so
            // "r" is unambiguous: prefer a Raise(_) action if present, else an
            // AllIn (forced-all-in raise scenarios).
            available
                .iter()
                .position(|a| matches!(a, Action::Raise(_)))
                .or_else(|| available.iter().position(|a| matches!(a, Action::AllIn(_))))
                .ok_or_else(|| SolveError::UnplayableLine("no raise action available".to_string()))
        }
        _ if token.starts_with('b') => {
            // bNN: NN is a target percent-of-pot; pick the Bet/Raise/AllIn
            // whose *actual* percent-of-pot (derived from its chip amount
            // and the live pot at this node, not its rank/index among
            // `available`) is closest to NN.
            let target: f64 = token[1..]
                .parse()
                .map_err(|_| SolveError::UnplayableLine(format!("bad bet token '{token}'")))?;

            let mut best: Option<(usize, f64)> = None;
            for (i, action) in available.iter().enumerate() {
                let pct = match action {
                    Action::Bet(amount) => Some(bet_size_pct(*amount, pot)),
                    Action::Raise(amount) => Some(raise_increment_pct(*amount, prev_amount, pot)),
                    Action::AllIn(amount) if prev_amount > 0 => {
                        Some(raise_increment_pct(*amount, prev_amount, pot))
                    }
                    Action::AllIn(amount) => Some(bet_size_pct(*amount, pot)),
                    _ => None,
                };
                if let Some(pct) = pct {
                    let dist = (target - pct).abs();
                    if best.map(|(_, d): (usize, f64)| dist < d).unwrap_or(true) {
                        best = Some((i, dist));
                    }
                }
            }
            best.map(|(i, _)| i).ok_or_else(|| {
                SolveError::UnplayableLine(format!("no bet/raise/allin action matches '{token}'"))
            })
        }
        _ => Err(SolveError::UnplayableLine(format!(
            "unrecognized line token '{token}'"
        ))),
    }
}

/// The amount already committed by the player who is *not* to act at the
/// current node - i.e. what a `Call` would match, `0` if nobody has bet yet
/// this betting round. Used to interpret `Raise`'s stored amount (a new
/// total contribution, not an increment) as a percent-of-pot raise size.
fn prev_amount_to_call(game: &PostFlopGame) -> i32 {
    let [oop, ip] = game.total_bet_amount();
    oop.max(ip)
}

/// Walks `line` from the tree root, returning `Ok(())` once `game`'s current
/// node is the node addressed by the line.
fn apply_line(game: &mut PostFlopGame, line: &str) -> Result<(), SolveError> {
    if line.is_empty() {
        return Ok(());
    }
    for token in line.split('-') {
        let available = game.available_actions();
        let pot = game.current_pot();
        let prev_amount = prev_amount_to_call(game);
        let idx = resolve_token(token, &available, pot, prev_amount)?;
        game.play(idx);
    }
    Ok(())
}

/// Converts the acting player's `available_actions()` into contract action
/// labels aligned to array order, e.g. `["check", "bet_66", "allin"]`.
///
/// `pot` and `prev_amount` must be the actual pot-relative reference at the
/// *node being labeled* (`PostFlopGame::current_pot()` / the amount a Call
/// would match there), not the tree's fixed root `starting_pot` - percentages
/// are always relative to the real pot at the node the requested `line`
/// walks to, which differs from the root pot for any non-empty `line`.
fn action_labels(actions: &[Action], pot: i32, prev_amount: i32) -> Vec<String> {
    actions
        .iter()
        .map(|a| match a {
            Action::Check => "check".to_string(),
            Action::Call => "call".to_string(),
            Action::Fold => "fold".to_string(),
            Action::Bet(amount) => {
                format!("bet_{}", bet_size_pct(*amount, pot).round() as i64)
            }
            Action::Raise(amount) => {
                let pct = raise_increment_pct(*amount, prev_amount, pot).round() as i64;
                format!("raise_{pct}")
            }
            Action::AllIn(_) => "allin".to_string(),
            other => format!("{other:?}").to_lowercase(),
        })
        .collect()
}

/// Percent-of-pot for a `Bet`/`AllIn`-at-a-check-fronted-node action: the
/// full chip amount is the bet, sized against the live pot at this node.
/// Returns the raw (unrounded) percentage; round only when formatting.
fn bet_size_pct(amount: i32, pot: i32) -> f64 {
    amount as f64 / pot as f64 * 100.0
}

/// Percent-of-pot for a `Raise` (or an `AllIn` played over an existing bet):
/// `amount` is the player's new *total* contribution, so the raise's actual
/// size is the increment over `prev_amount` (what a Call would have cost),
/// and that increment is sized against the pot *including* the call
/// (`pot`, which already accounts for the opponent's bet - see
/// `PostFlopGame::current_pot`'s doc comment). This matches the library's
/// own raise-sizing convention (`ActionTree::push_actions`:
/// `amount = prev_amount + (pot * ratio).round()` for `BetSize::PotRelative`
/// raises). Returns the raw (unrounded) percentage; round only when
/// formatting.
fn raise_increment_pct(amount: i32, prev_amount: i32, pot: i32) -> f64 {
    (amount - prev_amount) as f64 / pot as f64 * 100.0
}

/// Solves a `Spot`, enforcing the ADR-003 memory budget.
///
/// `mem_budget_bytes` is the compressed-storage budget (`SOLVER_MEM_BUDGET_BYTES`).
///
/// `threads` controls the size of the rayon pool the CFR loop's internal
/// fork-join parallelism (over sibling actions/hand combos at each node —
/// see `crate::threads`) runs against: `Some(n)` installs a scoped pool of
/// exactly `n` threads for the duration of the solve; `None` runs against
/// whatever pool is already current (the process's default global pool,
/// which rayon sizes to all logical cores) — i.e. the historical, unconfigured
/// behavior from before this parameter existed.
pub fn solve_spot(
    spot: &Spot,
    key: &str,
    mem_budget_bytes: u64,
    threads: Option<usize>,
) -> Result<Solution, SolveError> {
    let root_state = root_state_for_board(&spot.board).map_err(SolveError::Internal)?;
    let card_config = parse_card_config(spot).map_err(SolveError::Internal)?;

    // Try the full v1 menu first; if over budget on the flop root, fall back
    // to dropping the 33% bet (ADR-003 step 4). Turn/river-rooted games don't
    // have a flop bet to drop, so there is no fallback for them in v1 - if
    // over budget, they are rejected as-is (documented in README).
    let full_config = build_tree_config(root_state, spot.stack_bucket_bb);
    let mut game = build_game(card_config.clone(), full_config)?;
    let (_, mut compressed) = game.memory_usage();
    let mut used_fallback = false;

    if compressed > mem_budget_bytes && root_state == BoardState::Flop {
        let fallback_config = build_tree_config_fallback(root_state, spot.stack_bucket_bb);
        game = build_game(card_config, fallback_config)?;
        compressed = game.memory_usage().1;
        used_fallback = true;
    }

    if compressed > mem_budget_bytes {
        return Err(SolveError::OverBudget {
            measured_bytes: compressed,
            budget_bytes: mem_budget_bytes,
        });
    }

    game.allocate_memory(true); // compression ON per ADR-003

    let target_exploitability =
        game.tree_config().starting_pot as f32 * (TARGET_EXPLOITABILITY_PCT_POT / 100.0);
    let achieved_exploitability = crate::threads::run_with_threads(threads, || {
        run_cfr(&mut game, MAX_ITERATIONS, target_exploitability, false)
    });

    apply_line(&mut game, &spot.line)?;

    if game.is_terminal_node() {
        return Err(SolveError::UnplayableLine(
            "line reaches a terminal node; no further strategy to report".to_string(),
        ));
    }
    if game.is_chance_node() {
        return Err(SolveError::UnplayableLine(
            "line reaches a chance (card-dealing) node; not a decision point".to_string(),
        ));
    }

    game.cache_normalized_weights();

    let player = game.current_player();
    let available = game.available_actions();
    let starting_pot = game.tree_config().starting_pot;
    // The pot/prev_amount at the *node the line walks to*, not the tree's
    // fixed root pot - see `action_labels`'s doc comment. For an empty
    // `line`, this node is the root, so `node_pot == starting_pot`.
    let node_pot = game.current_pot();
    let node_prev_amount = prev_amount_to_call(&game);
    let actions = action_labels(&available, node_pot, node_prev_amount);
    let num_actions = available.len();

    let combos = game.private_cards(player);
    let combo_strings = postflop_solver::holes_to_strings(combos).map_err(SolveError::Internal)?;
    let num_hands = combos.len();

    let strategy_flat = game.strategy(); // [action][hand], len = num_actions * num_hands
    let ev_flat = game.expected_values_detail(player); // same layout

    let mut strategy = std::collections::BTreeMap::new();
    let mut evs_bb = std::collections::BTreeMap::new();

    for (hand_idx, combo) in combo_strings.iter().enumerate() {
        let mut freqs = Vec::with_capacity(num_actions);
        let mut evs = Vec::with_capacity(num_actions);
        for action_idx in 0..num_actions {
            let flat_idx = hand_idx + action_idx * num_hands;
            freqs.push(strategy_flat[flat_idx] as f64);
            evs.push(ev_flat[flat_idx] as f64 / CHIPS_PER_BB);
        }
        strategy.insert(combo.clone(), freqs);
        evs_bb.insert(combo.clone(), evs);
    }

    tracing::info!(
        key,
        used_fallback,
        achieved_exploitability,
        "solve complete"
    );

    Ok(Solution {
        key: key.to_string(),
        tree_config_version: spot.tree_config_version,
        solver_version: SOLVER_VERSION.to_string(),
        exploitability_pct_pot: (achieved_exploitability as f64 / starting_pot as f64) * 100.0,
        actions,
        strategy,
        evs_bb,
    })
}

fn build_game(
    card_config: CardConfig,
    tree_config: TreeConfig,
) -> Result<PostFlopGame, SolveError> {
    let action_tree =
        postflop_solver::ActionTree::new(tree_config).map_err(SolveError::Internal)?;
    PostFlopGame::with_config(card_config, action_tree).map_err(SolveError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(board: &str, line: &str, stack_bucket_bb: i64) -> Spot {
        Spot {
            variant: "NLHE".to_string(),
            pot_type: "srp".to_string(),
            position_pair: "BTNvBB".to_string(),
            stack_bucket_bb,
            board: board.to_string(),
            line: line.to_string(),
            tree_config_version: 1,
        }
    }

    #[test]
    fn over_budget_spot_is_rejected_with_explicit_numbers() {
        // A tiny budget forces rejection even for the smallest tree we can
        // build; this exercises the "reject with the measured requirement
        // named" path from ADR-003 without needing a genuinely huge solve.
        let s = spot("Kd7c2s", "", 100);
        let err = solve_spot(&s, "test-key", 1024, None).unwrap_err();
        match err {
            SolveError::OverBudget {
                measured_bytes,
                budget_bytes,
            } => {
                assert!(measured_bytes > budget_bytes);
                assert_eq!(budget_bytes, 1024);
            }
            other => panic!("expected OverBudget, got {other:?}"),
        }
    }

    #[test]
    fn turn_rooted_small_spot_solves_within_budget() {
        let s = spot("Kd7c2s9h", "", 100);
        let solution = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024, None)
            .expect("turn-rooted small spot should solve under the 4GB budget");

        assert!(!solution.actions.is_empty());
        assert!(!solution.strategy.is_empty());
        assert_eq!(solution.strategy.len(), solution.evs_bb.len());
        assert!(solution.exploitability_pct_pot <= 0.3 + 1e-6);

        for (combo, freqs) in &solution.strategy {
            assert_eq!(freqs.len(), solution.actions.len());
            let sum: f64 = freqs.iter().sum();
            assert!(
                (sum - 1.0).abs() < 1e-3,
                "strategy[{combo}] sums to {sum}, not ~1.0"
            );
        }
    }

    #[test]
    fn explicit_thread_count_solves_correctly_same_as_default_pool() {
        // Wires `Some(n)` all the way through `solve_spot` -> `threads::run_with_threads`
        // -> the CFR loop, on a fast turn-rooted spot. Asserts the *shape* of
        // a valid solution (frequencies sum to ~1, exploitability under
        // target) rather than pinning exact values here: the point of this
        // test is "the plumbing works and produces a valid solution," not
        // pinning a specific number that would make this test brittle to
        // unrelated solver changes. Separately (see README "Determinism
        // under --threads"), we measured that this vendored solver's
        // parallel step happens to be thread-count-invariant in practice
        // (disjoint per-action writes, fixed-order reduction) - re-solving
        // this exact spot at threads 1/2/4/12 produced byte-identical
        // output. Per ADR-003/§10.5 posture, the regression suite compares
        // within tolerance, not byte-equality, regardless - that tolerance
        // is what would absorb any future divergence, not a change made
        // here.
        let s = spot("Kd7c2s9h", "", 100);
        let solution = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024, Some(2))
            .expect("turn-rooted small spot should solve under the 4GB budget with threads=2");

        assert!(!solution.actions.is_empty());
        assert!(!solution.strategy.is_empty());
        assert!(solution.exploitability_pct_pot <= 0.3 + 1e-6);

        for (combo, freqs) in &solution.strategy {
            let sum: f64 = freqs.iter().sum();
            assert!(
                (sum - 1.0).abs() < 1e-3,
                "strategy[{combo}] sums to {sum}, not ~1.0"
            );
        }
    }

    #[test]
    fn unplayable_line_is_reported() {
        // "c" (call) requested at the tree root: no bet has happened yet, so
        // the only actions are check/bet/allin - there is nothing to call.
        // (Note: "r" is not a good negative case here - with no raise action
        // present, "r" falls back to the all-in action per the documented
        // v1 approximation in `resolve_token`, so it resolves successfully.)
        let s = spot("Kd7c2s9h", "c", 100);
        let err = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024, None).unwrap_err();
        assert!(matches!(err, SolveError::UnplayableLine(_)));
    }

    // --- Regression tests for pot-relative bet/raise sizing (findings 1 & 3) ---
    //
    // These are pure unit tests against `resolve_token`/`bet_size_pct`/
    // `raise_increment_pct` with synthetic `Action` slices - no `PostFlopGame`
    // needed, so they run in microseconds instead of requiring a real (slow)
    // flop-rooted CFR solve. The full pipeline (tree -> apply_line ->
    // action_labels, wired through `PostFlopGame::current_pot()`) is also
    // exercised end-to-end by `raise_label_reflects_actual_node_pot_not_root`
    // below using a fast turn-rooted spot.

    #[test]
    fn bet_size_pct_is_relative_to_the_given_pot_not_a_fixed_constant() {
        // A 66-chip bet into a 200-chip pot is 33%, but the same 66-chip bet
        // into a 464-chip pot (e.g. after the pot grew walking down a non-
        // empty line) is only ~14%. `bet_size_pct` must reflect whichever
        // pot it's told about, not a fixed reference.
        assert_eq!(bet_size_pct(66, 200).round() as i64, 33);
        assert_eq!(bet_size_pct(66, 464).round() as i64, 14);
    }

    #[test]
    fn raise_increment_pct_uses_the_increment_over_prev_amount_not_the_raw_total() {
        // Raise(343) over a prior bet of 66, facing a pot of 332 (the true
        // node-relative pot from the review's reproduction: starting_pot=200
        // plus both players' committed chips 66+66=132) - the raise's actual
        // size is the 277-chip increment over the 66 already in, i.e. ~83%
        // of the 332 pot it's sized against. This is the exact scenario from
        // finding 1: with the old code (`raise_pct(343, 200)` = 172%), the
        // label would say "raise_172", wildly different from the true
        // pot-relative size.
        let pct = raise_increment_pct(343, 66, 332);
        assert!(
            (pct - 83.4).abs() < 1.0,
            "expected ~83% (277/332), got {pct}%"
        );
    }

    #[test]
    fn resolve_token_bet_picks_by_actual_pot_percent_not_array_rank() {
        // Reproduces finding 3 exactly: available_actions() = [Check,
        // Bet(66), Bet(132), AllIn(2000)] against a 200-chip pot (this is
        // the real ADR-003 flop menu {33%, 66%, allin} - Bet(66) is the 33%-
        // of-pot bet, Bet(132) is the 66%-of-pot bet). The old rank*33
        // heuristic picked whichever action's *array index* happened to
        // multiply out close to the target, regardless of its real percent
        // (e.g. for "b66" it computed rank 2's dist as |66 - 2*33| = 0 and
        // picked Bet(132) purely by coincidence of both being 66 - this
        // asserts the actual chip-amount-derived percent is what's used, by
        // checking both a case where the coincidence would have given the
        // same answer and one where it plainly would not).
        let available = [
            Action::Check,
            Action::Bet(66),
            Action::Bet(132),
            Action::AllIn(2000),
        ];
        let idx = resolve_token("b33", &available, 200, 0).unwrap();
        assert_eq!(
            idx, 1,
            "b33 must resolve to Bet(66) (66/200 = 33% of pot), not by array rank"
        );

        let idx = resolve_token("b66", &available, 200, 0).unwrap();
        assert_eq!(
            idx, 2,
            "b66 must resolve to Bet(132) (132/200 = 66% of pot)"
        );
    }

    #[test]
    fn resolve_token_raise_picks_by_increment_over_prev_amount() {
        // Facing a bet of 66 into a pot of 332 (200 + 66 + 66, matching the
        // review's reproduction), Raise(343) is a ~83% raise (277/332). A
        // caller asking for "b83" should resolve to the raise, not
        // accidentally match against Call or Fold (which carry no percent).
        let available = [Action::Fold, Action::Call, Action::Raise(343)];
        let idx = resolve_token("b83", &available, 332, 66).unwrap();
        assert_eq!(idx, 2, "b83 must resolve to the Raise action");
    }

    #[test]
    fn resolve_token_distinguishes_actions_the_old_index_times_33_heuristic_could_not() {
        // A shape the review specifically calls out: Fold/Call preceding
        // two or more bet/raise options such that rank*33 doesn't line up
        // with the true percent. Here a facing-a-bet node offers a small
        // raise and a much larger (near-shove) raise; asking for the small
        // one must not accidentally resolve to the large one just because
        // of array position.
        let available = [
            Action::Fold,
            Action::Call,
            Action::Raise(200), // prev_amount=100, pot=400 -> (200-100)/400 = 25%
            Action::Raise(500), // (500-100)/400 = 100%
        ];
        let idx = resolve_token("b25", &available, 400, 100).unwrap();
        assert_eq!(idx, 2, "b25 must resolve to the smaller raise");

        let idx = resolve_token("b100", &available, 400, 100).unwrap();
        assert_eq!(idx, 3, "b100 must resolve to the larger raise");
    }

    #[test]
    fn action_labels_use_the_given_node_pot_not_a_fixed_constant() {
        // Direct test of finding 1: the same Bet(66)/Raise(343) actions
        // produce different labels depending on the pot they're labeled
        // against - proving the label is derived from the passed-in `pot`,
        // not a fixed root `starting_pot` baked into the function.
        let actions = [Action::Bet(66)];
        assert_eq!(action_labels(&actions, 200, 0), vec!["bet_33"]);
        assert_eq!(action_labels(&actions, 464, 0), vec!["bet_14"]);

        let raise_actions = [Action::Raise(343)];
        assert_eq!(
            action_labels(&raise_actions, 332, 66),
            vec!["raise_83"],
            "labeled against the true node pot (332), matching the review's ~64.7%-of-pot \
             finding once expressed as a raise-increment percent"
        );
    }

    #[test]
    fn raise_label_reflects_actual_node_pot_not_root() {
        // End-to-end regression for finding 1, using the review's exact
        // repro shape (line "x-b66" landing on the responder's raise
        // decision) but on a fast turn-rooted spot so this stays well under
        // the cargo-test time budget. Confirms the full solve_spot pipeline
        // (apply_line -> action_labels) is wired through the real node pot,
        // not `tree_config().starting_pot`.
        //
        // Expected math for this exact tree (turn menu is {66%, allin},
        // raise size 2.6x the previous bet): root pot 200 -> IP bets 66% of
        // it = Bet(132) -> facing that bet, the node pot is
        // 200 + 0 (OOP's committed) + 132 (IP's committed) = 332, and the
        // raise size is round(132 * 2.6) = 343, i.e. Raise(343). The raise's
        // actual increment over the 132 already in is 211 chips, which is
        // 211/332 = 63.55% =: "raise_64" once rounded. The old buggy code
        // would have reported `raise_pct(343, 200)` = round(343/200*100) =
        // "raise_172" instead - a completely different (and wrong) number.
        let s = spot("Kd7c2s9h", "x-b66", 100);
        let solution = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024, None)
            .expect("turn-rooted x-b66 line should resolve to a real decision node");

        assert_eq!(
            solution.actions,
            vec!["fold", "call", "raise_64"],
            "raise label must reflect the true node-relative pot (raise_64), not the buggy \
             root-relative figure (raise_172)"
        );
    }
}
