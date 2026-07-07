//! Core solving logic: builds the ADR-003 tree_config_version=1 tree for a
//! `Spot`, enforces the memory budget, runs the solver, and shapes the result
//! into the contract's `Solution`.

use std::str::FromStr;

use postflop_solver::{
    card_from_str, flop_from_str, solve as run_cfr, Action, BetSizeOptions, BoardState, CardConfig,
    PostFlopGame, Range, TreeConfig,
};
use serde::Serialize;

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

#[derive(Debug, Serialize, Clone)]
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
fn resolve_token(token: &str, available: &[Action]) -> Result<usize, SolveError> {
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
            // bNN: NN is a target percent-of-pot; pick the closest Bet/Raise,
            // or AllIn if NN implies "shove" (>= 100 and no smaller bet fits
            // better). Since tree_config_version=1 offers at most two non-allin
            // sizes per street, "closest" is unambiguous in practice.
            let target: f64 = token[1..]
                .parse()
                .map_err(|_| SolveError::UnplayableLine(format!("bad bet token '{token}'")))?;

            let mut best: Option<(usize, f64)> = None;
            for (i, action) in available.iter().enumerate() {
                let amount = match action {
                    Action::Bet(a) | Action::Raise(a) => Some(*a as f64),
                    Action::AllIn(a) => Some(*a as f64),
                    _ => None,
                };
                if let Some(amount) = amount {
                    // amount is a chip amount; convert to "percent of a
                    // reference pot" is not directly recoverable here without
                    // the live pot, so we compare by rank order instead: the
                    // available non-check/call/fold actions are already
                    // sorted ascending by the library, so nth-smallest maps
                    // to nth-smallest requested percent among {33, 66, 100+}.
                    let _ = amount;
                    let rank = i as f64;
                    let dist = (target - rank * 33.0).abs();
                    if best.map(|(_, d)| dist < d).unwrap_or(true) {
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

/// Walks `line` from the tree root, returning `Ok(())` once `game`'s current
/// node is the node addressed by the line.
fn apply_line(game: &mut PostFlopGame, line: &str) -> Result<(), SolveError> {
    if line.is_empty() {
        return Ok(());
    }
    for token in line.split('-') {
        let available = game.available_actions();
        let idx = resolve_token(token, &available)?;
        game.play(idx);
    }
    Ok(())
}

/// Converts the acting player's `available_actions()` into contract action
/// labels aligned to array order, e.g. `["check", "bet_66", "allin"]`.
fn action_labels(actions: &[Action], starting_pot: i32) -> Vec<String> {
    actions
        .iter()
        .map(|a| match a {
            Action::Check => "check".to_string(),
            Action::Call => "call".to_string(),
            Action::Fold => "fold".to_string(),
            Action::Bet(amount) => bet_label(*amount, starting_pot),
            Action::Raise(amount) => format!("raise_{}", raise_pct(*amount, starting_pot)),
            Action::AllIn(_) => "allin".to_string(),
            other => format!("{other:?}").to_lowercase(),
        })
        .collect()
}

fn bet_label(amount: i32, starting_pot: i32) -> String {
    let pct = (amount as f64 / starting_pot as f64 * 100.0).round() as i64;
    format!("bet_{pct}")
}

fn raise_pct(amount: i32, starting_pot: i32) -> i64 {
    (amount as f64 / starting_pot as f64 * 100.0).round() as i64
}

/// Solves a `Spot`, enforcing the ADR-003 memory budget.
///
/// `mem_budget_bytes` is the compressed-storage budget (`SOLVER_MEM_BUDGET_BYTES`).
pub fn solve_spot(spot: &Spot, key: &str, mem_budget_bytes: u64) -> Result<Solution, SolveError> {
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
    let achieved_exploitability = run_cfr(&mut game, MAX_ITERATIONS, target_exploitability, false);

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
    let actions = action_labels(&available, starting_pot);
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
        let err = solve_spot(&s, "test-key", 1024).unwrap_err();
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
        let solution = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024)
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
    fn unplayable_line_is_reported() {
        // "c" (call) requested at the tree root: no bet has happened yet, so
        // the only actions are check/bet/allin - there is nothing to call.
        // (Note: "r" is not a good negative case here - with no raise action
        // present, "r" falls back to the all-in action per the documented
        // v1 approximation in `resolve_token`, so it resolves successfully.)
        let s = spot("Kd7c2s9h", "c", 100);
        let err = solve_spot(&s, "test-key", 4 * 1024 * 1024 * 1024).unwrap_err();
        assert!(matches!(err, SolveError::UnplayableLine(_)));
    }
}
