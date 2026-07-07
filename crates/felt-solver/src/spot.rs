//! The `Spot` request type mirrored from `api/solver_api.yaml`, plus validation.
//!
//! Field order here matches the contract's `required` list; that order has no
//! bearing on the solve key (see `key.rs`), which re-serializes canonically.

use serde::{Deserialize, Serialize};

/// The eight positions in ADR-002's 8-max-capable position set.
pub const POSITIONS: &[&str] = &["UTG", "UTG1", "LJ", "HJ", "CO", "BTN", "SB", "BB"];

/// Stack buckets the contract allows.
pub const STACK_BUCKETS: &[i64] = &[20, 40, 60, 100, 150];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Spot {
    pub variant: String,
    pub pot_type: String,
    pub position_pair: String,
    pub stack_bucket_bb: i64,
    pub board: String,
    pub line: String,
    pub tree_config_version: u32,
}

/// A validation failure naming the offending field, per the contract's 422 response.
#[derive(Debug, Clone, Serialize)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

impl ValidationError {
    fn new(field: &str, message: impl Into<String>) -> Self {
        Self {
            field: field.to_string(),
            message: message.into(),
        }
    }
}

/// Highest `tree_config_version` this service understands.
pub const MAX_TREE_CONFIG_VERSION: u32 = 1;

/// Validates a `Spot` against the contract's constraints plus felt-solver's own
/// grammar checks (board format, line grammar, known buckets/versions).
///
/// Returns the first offending field found (contract calls for naming "the"
/// offending field, singular).
pub fn validate(spot: &Spot) -> Result<(), ValidationError> {
    if spot.variant != "NLHE" {
        return Err(ValidationError::new(
            "variant",
            format!("must be 'NLHE', got '{}'", spot.variant),
        ));
    }

    if !matches!(spot.pot_type.as_str(), "srp" | "3bp" | "4bp") {
        return Err(ValidationError::new(
            "pot_type",
            format!("must be one of srp|3bp|4bp, got '{}'", spot.pot_type),
        ));
    }

    validate_position_pair(&spot.position_pair)?;

    if !STACK_BUCKETS.contains(&spot.stack_bucket_bb) {
        return Err(ValidationError::new(
            "stack_bucket_bb",
            format!(
                "unknown stack bucket {}; must be one of {:?}",
                spot.stack_bucket_bb, STACK_BUCKETS
            ),
        ));
    }

    validate_board(&spot.board)?;
    validate_line(&spot.line)?;

    if spot.tree_config_version == 0 || spot.tree_config_version > MAX_TREE_CONFIG_VERSION {
        return Err(ValidationError::new(
            "tree_config_version",
            format!(
                "unknown tree_config_version {} (this service supports 1..={})",
                spot.tree_config_version, MAX_TREE_CONFIG_VERSION
            ),
        ));
    }

    Ok(())
}

fn validate_position_pair(pair: &str) -> Result<(), ValidationError> {
    let Some((agg, def)) = split_position_pair(pair) else {
        return Err(ValidationError::new(
            "position_pair",
            format!("bad position_pair grammar: '{pair}' (expected e.g. 'BTNvBB')"),
        ));
    };

    if !POSITIONS.contains(&agg) || !POSITIONS.contains(&def) {
        return Err(ValidationError::new(
            "position_pair",
            format!("unknown position in pair '{pair}'"),
        ));
    }

    Ok(())
}

/// Splits `"BTNvBB"` into `("BTN", "BB")`. Tries every position name as a
/// candidate prefix before the `v` separator so that e.g. `UTG1vUTG` (both
/// starting with `UTG`) parses unambiguously.
fn split_position_pair(pair: &str) -> Option<(&str, &str)> {
    for &agg in POSITIONS {
        if let Some(rest) = pair.strip_prefix(agg) {
            if let Some(def) = rest.strip_prefix('v') {
                if !def.is_empty() {
                    return Some((agg, def));
                }
            }
        }
    }
    None
}

fn validate_board(board: &str) -> Result<(), ValidationError> {
    let chars: Vec<char> = board.chars().collect();
    if !chars.len().is_multiple_of(2) {
        return Err(ValidationError::new(
            "board",
            format!("malformed board '{board}': odd character count"),
        ));
    }
    let num_cards = chars.len() / 2;
    if !(3..=5).contains(&num_cards) {
        return Err(ValidationError::new(
            "board",
            format!("malformed board '{board}': must have 3-5 cards, got {num_cards}"),
        ));
    }

    let mut seen = std::collections::HashSet::new();
    for pair in chars.chunks(2) {
        let rank = pair[0];
        let suit = pair[1];
        if !"23456789TJQKA".contains(rank) {
            return Err(ValidationError::new(
                "board",
                format!("malformed board '{board}': bad rank '{rank}'"),
            ));
        }
        if !"cdhs".contains(suit) {
            return Err(ValidationError::new(
                "board",
                format!("malformed board '{board}': bad suit '{suit}'"),
            ));
        }
        if !seen.insert((rank, suit)) {
            return Err(ValidationError::new(
                "board",
                format!("malformed board '{board}': duplicate card {rank}{suit}"),
            ));
        }
    }

    Ok(())
}

/// Validates the dash-separated line grammar: `x|bNN|c|r|f` tokens, empty
/// string permitted (flop root).
fn validate_line(line: &str) -> Result<(), ValidationError> {
    if line.is_empty() {
        return Ok(());
    }
    for token in line.split('-') {
        if token.is_empty() {
            return Err(ValidationError::new(
                "line",
                format!("bad line grammar '{line}': empty token"),
            ));
        }
        let valid = match token {
            "x" | "c" | "r" | "f" => true,
            _ => {
                if let Some(pct) = token.strip_prefix('b') {
                    !pct.is_empty() && pct.chars().all(|c| c.is_ascii_digit())
                } else {
                    false
                }
            }
        };
        if !valid {
            return Err(ValidationError::new(
                "line",
                format!("bad line grammar '{line}': invalid token '{token}'"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_spot() -> Spot {
        Spot {
            variant: "NLHE".to_string(),
            pot_type: "srp".to_string(),
            position_pair: "BTNvBB".to_string(),
            stack_bucket_bb: 100,
            board: "Kd7c2s".to_string(),
            line: "".to_string(),
            tree_config_version: 1,
        }
    }

    #[test]
    fn valid_spot_passes() {
        assert!(validate(&base_spot()).is_ok());
    }

    #[test]
    fn bad_position_pair_grammar() {
        let mut s = base_spot();
        s.position_pair = "BTN-BB".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "position_pair");
    }

    #[test]
    fn unknown_position_in_pair() {
        let mut s = base_spot();
        s.position_pair = "ZZZvBB".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "position_pair");
    }

    #[test]
    fn ambiguous_prefix_position_pair_parses() {
        // UTG1 vs UTG share a prefix; make sure longest/whole-name match wins.
        let mut s = base_spot();
        s.position_pair = "UTG1vUTG".to_string();
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn unknown_stack_bucket() {
        let mut s = base_spot();
        s.stack_bucket_bb = 75;
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "stack_bucket_bb");
    }

    #[test]
    fn malformed_board_odd_chars() {
        let mut s = base_spot();
        s.board = "Kd7c2".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "board");
    }

    #[test]
    fn malformed_board_bad_rank() {
        let mut s = base_spot();
        s.board = "Zd7c2s".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "board");
    }

    #[test]
    fn malformed_board_too_few_cards() {
        let mut s = base_spot();
        s.board = "Kd7c".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "board");
    }

    #[test]
    fn bad_line_grammar() {
        let mut s = base_spot();
        s.line = "x-zz".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "line");
    }

    #[test]
    fn valid_line_with_bet() {
        let mut s = base_spot();
        s.line = "x-b66-c".to_string();
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn unknown_tree_config_version() {
        let mut s = base_spot();
        s.tree_config_version = 99;
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "tree_config_version");
    }

    #[test]
    fn bad_variant() {
        let mut s = base_spot();
        s.variant = "PLO".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "variant");
    }

    #[test]
    fn bad_pot_type() {
        let mut s = base_spot();
        s.pot_type = "5bp".to_string();
        let err = validate(&s).unwrap_err();
        assert_eq!(err.field, "pot_type");
    }
}
