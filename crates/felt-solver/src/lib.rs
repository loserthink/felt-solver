pub mod batch;
pub mod cache;
pub mod error;
pub mod key;
pub mod persistence;
pub mod ranges;
pub mod routes;
pub mod solve;
pub mod spot;
pub mod threads;

/// Default in-process memory budget (bytes, compressed storage) enforced
/// after tree construction, per ADR-003. Overridable via
/// `SOLVER_MEM_BUDGET_BYTES`.
pub const DEFAULT_MEM_BUDGET_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB

/// ADR-003: "queue concurrency 1-2".
pub const DEFAULT_WORKERS: usize = 2;
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;
