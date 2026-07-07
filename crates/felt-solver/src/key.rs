//! Deterministic solve-key computation.
//!
//! The key is the sha256 hex digest of the *canonical* JSON serialization of a
//! `Spot`: object keys sorted lexicographically, no insignificant whitespace,
//! numbers written in minimal JSON form (`serde_json`'s default number
//! formatting), UTF-8 strings emitted as-is (no `\uXXXX` escapes beyond what
//! `serde_json` requires for control characters).
//!
//! Concretely: build a `serde_json::Value` from the `Spot` (this yields a
//! `Map` — by default an insertion-ordered map unless the `preserve_order`
//! feature is used, which we do use, but we explicitly sort keys below so the
//! output does not depend on struct field order or that feature flag), then
//! serialize with `serde_json::to_string` (which emits no extra whitespace).
//!
//! This exact recipe must be reproduced by the private monorepo's
//! canonicalization layer; changing it is a breaking change to the solve key.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::spot::Spot;

/// Recursively sorts all object keys in a `serde_json::Value`, in place semantics
/// via reconstruction (serde_json::Map does not support in-place key sort).
fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonicalize(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut sorted = serde_json::Map::new();
            for (k, v) in entries {
                sorted.insert(k, v);
            }
            Value::Object(sorted)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// Produces the exact canonical JSON bytes for a `Spot` (sorted keys, no
/// whitespace). Exposed for tests and for documentation/debugging; the
/// private repo's canonicalization layer must reproduce these bytes exactly.
pub fn canonical_json(spot: &Spot) -> String {
    let value = serde_json::to_value(spot).expect("Spot always serializes");
    let canonical = canonicalize(&value);
    serde_json::to_string(&canonical).expect("canonical Value always serializes")
}

/// Computes the sha256-hex solve key for a `Spot`.
pub fn solve_key(spot: &Spot) -> String {
    let canonical = canonical_json(spot);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hasher.finalize();
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot() -> Spot {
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
    fn same_spot_same_key() {
        let a = solve_key(&spot());
        let b = solve_key(&spot());
        assert_eq!(a, b);
        assert_eq!(a.len(), 64); // sha256 hex
    }

    #[test]
    fn different_spot_different_key() {
        let a = spot();
        let mut b = spot();
        b.line = "x".to_string();
        assert_ne!(solve_key(&a), solve_key(&b));
    }

    #[test]
    fn field_order_does_not_affect_key() {
        // Construct the same logical Spot two different ways at the JSON
        // level (field order permuted) and confirm canonicalization erases
        // the difference.
        let a = spot();
        let key_a = solve_key(&a);

        let permuted_json = serde_json::json!({
            "tree_config_version": 1,
            "line": "",
            "board": "Kd7c2s",
            "stack_bucket_bb": 100,
            "position_pair": "BTNvBB",
            "pot_type": "srp",
            "variant": "NLHE",
        });
        let b: Spot = serde_json::from_value(permuted_json).unwrap();
        let key_b = solve_key(&b);

        assert_eq!(key_a, key_b);
    }

    #[test]
    fn canonical_json_has_no_whitespace_and_sorted_keys() {
        let json = canonical_json(&spot());
        assert!(!json.contains(' '));
        assert!(!json.contains('\n'));
        // "board" < "line" < "pot_type" < "position_pair" < "stack_bucket_bb"
        // < "tree_config_version" < "variant" lexicographically.
        let board_pos = json.find("\"board\"").unwrap();
        let variant_pos = json.find("\"variant\"").unwrap();
        assert!(board_pos < variant_pos);
    }
}
