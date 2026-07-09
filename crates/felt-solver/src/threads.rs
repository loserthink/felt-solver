//! Rayon thread-pool sizing for the solve path.
//!
//! `postflop-solver`'s CFR loop parallelizes internally via rayon's fork-join
//! primitives (`into_par_iter().for_each(...)` over a node's child actions,
//! gated per-node by `enable_parallelization()` — see the vendored crate's
//! `utility.rs`/`solver.rs`). It never constructs its own thread pool; every
//! parallel call runs against whatever rayon pool is "current" at the call
//! site (the process-wide global pool by default, or a scoped pool installed
//! via [`rayon::ThreadPool::install`]).
//!
//! Because the `rayon` feature is on by default for `postflop-solver`
//! (see `vendor/postflop-solver/Cargo.toml` `default = ["rayon"]`, not
//! overridden anywhere in this workspace), **a solve has always run
//! multithreaded** against rayon's default global pool, which sizes itself to
//! `std::thread::available_parallelism()` (all logical cores) the first time
//! it's used, unless the `RAYON_NUM_THREADS` env var is set first. Nothing in
//! this crate ever configured that pool explicitly before this module existed,
//! so "enabling" threading is really about making the *size* of that
//! parallelism an explicit, deliberate, per-invocation choice instead of an
//! implicit, unobserved default, and giving the two call sites (the HTTP
//! server and the batch CLI) different postures.
//!
//! CFR *iterations* are inherently sequential (each iteration's regret/
//! strategy update depends on the previous one) - the parallelism is *within*
//! one iteration's tree walk, across sibling actions at a node. This means
//! thread count mostly helps wide, shallow trees (many sibling actions/hand
//! combos to fan out) and has diminishing returns once threads exceed the
//! tree's branching factor at any given depth; it does not change the number
//! of CFR iterations needed to converge.
use std::num::NonZeroUsize;

/// Runs `f` against a rayon pool of exactly `threads` threads when `Some`,
/// or against whatever pool is already current (the process's default global
/// pool, sized to all logical cores per rayon's own default) when `None`.
///
/// `None` is the historical, unconfigured behavior: every solve before this
/// module existed ran this way. Passing `None` reproduces that exactly, so
/// callers that want "don't change anything" (e.g. the HTTP server's default
/// posture) can do so explicitly.
///
/// A scoped pool (built fresh per call and installed only for the duration of
/// `f`) is used instead of `rayon::ThreadPoolBuilder::build_global()` because
/// the global pool can only be configured once per process - the server and
/// batch code paths live in the same binary and must be able to choose
/// different thread counts (or no override at all) independently, including
/// across repeated calls within a single process (e.g. one batch run solving
/// many spots, or a long-lived server whose `SOLVER_THREADS` conceptually
/// applies per solve).
pub fn run_with_threads<F, T>(threads: Option<usize>, f: F) -> T
where
    F: FnOnce() -> T + Send,
    T: Send,
{
    match threads {
        None => f(),
        Some(n) => {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(n.max(1))
                .build()
                .expect("building a scoped rayon thread pool should not fail");
            pool.install(f)
        }
    }
}

/// Best-effort physical core count for CLI defaults (`felt-solver batch
/// --threads` with no explicit value).
///
/// Rust's standard library has no portable "physical cores" query -
/// [`std::thread::available_parallelism`] reports the number of threads the
/// program could expect to run concurrently, which on SMT/hyperthreaded
/// hardware is logical, not physical, core count. We use it anyway as the
/// best portable proxy (it *is* physical-core-accurate on non-SMT hardware,
/// e.g. Apple Silicon, and is a defensible default even where it isn't:
/// oversubscribing a CFR fan-out by 2x on an SMT box is a mild inefficiency,
/// not a correctness problem). Falls back to `1` in the (essentially
/// theoretical, per the stdlib docs) case the query fails.
pub fn default_batch_threads() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_with_threads_none_uses_whatever_pool_is_current() {
        // With `None`, no scoped pool is installed - `rayon::current_num_threads()`
        // reports whatever pool is already active (the global default here,
        // since no test in this process has installed a scoped pool yet).
        // We can't assert a specific number (it's machine-dependent), but we
        // can assert it's at least 1 and that no panic/deadlock occurs.
        let n = run_with_threads(None, rayon::current_num_threads);
        assert!(n >= 1);
    }

    #[test]
    fn run_with_threads_some_installs_a_pool_of_exactly_that_size() {
        for requested in [1, 2, 3] {
            let observed = run_with_threads(Some(requested), rayon::current_num_threads);
            assert_eq!(
                observed, requested,
                "expected a scoped pool of {requested} threads, rayon reports {observed}"
            );
        }
    }

    #[test]
    fn run_with_threads_some_actually_parallelizes_work_across_the_pool() {
        use rayon::prelude::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let max_concurrent = AtomicUsize::new(0);
        let current = AtomicUsize::new(0);

        run_with_threads(Some(4), || {
            (0..64).into_par_iter().for_each(|_| {
                let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                max_concurrent.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(5));
                current.fetch_sub(1, Ordering::SeqCst);
            });
        });

        assert!(
            max_concurrent.load(Ordering::SeqCst) > 1,
            "work should have run concurrently across the scoped pool"
        );
    }

    #[test]
    fn run_with_threads_zero_is_clamped_to_one_not_a_panic() {
        // rayon panics on `num_threads(0)`'s underlying invariant in some
        // versions; `.max(1)` guards against a caller passing 0 (e.g. a
        // misparsed `--threads 0`) causing a hard crash deep in a batch run.
        let observed = run_with_threads(Some(0), rayon::current_num_threads);
        assert_eq!(observed, 1);
    }

    #[test]
    fn default_batch_threads_is_at_least_one() {
        assert!(default_batch_threads() >= 1);
    }
}
