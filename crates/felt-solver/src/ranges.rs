//! v1 PLACEHOLDER preflop ranges.
//!
//! Every `position_pair` is solved with the SAME two hardcoded ranges below
//! (a reasonable BTN-open-range vs BB-defend-range), regardless of the actual
//! positions requested. This is a documented, intentional v1 approximation —
//! real per-pair ranges arrive with `contracts/ranges/*.json` in Phase 2 (see
//! the felt-solver README and ADR-003).
//!
//! The two ranges below are in `postflop-solver`'s range-string grammar (see
//! `postflop_solver::Range`'s docs in the vendored fork).

/// Placeholder "aggressor" (first position in `position_pair`, e.g. BTN in
/// `BTNvBB`) opening range.
pub const AGGRESSOR_RANGE: &str = "22+,A2s+,A9o+,K9s+,KTo+,Q9s+,QTo+,J9s+,JTo,T9s,98s,87s,76s,65s";

/// Placeholder "defender" (second position in `position_pair`, e.g. BB in
/// `BTNvBB`) defending range.
pub const DEFENDER_RANGE: &str =
    "22+,A2s+,A8o+,K5s+,K9o+,Q7s+,Q9o+,J7s+,J9o+,T7s+,T9o,96s+,86s+,75s+,64s+,54s";
