//! In-memory solution cache + bounded solve queue.
//!
//! Phase 2 will add persistence/object storage; `SolutionStore` is the trait
//! seam that a future on-disk/object-store-backed implementation would
//! implement instead of `InMemorySolutionStore`.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, RwLock};

use crate::solve::Solution;
use crate::spot::Spot;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryStatus {
    Queued,
    Solving,
}

#[derive(Debug, Clone)]
pub enum CacheEntry {
    Pending(EntryStatus),
    Done(Solution),
    Failed(String),
}

/// Trait seam for the solution store. Phase 2 may back this with an
/// object-store/on-disk implementation; v1 ships only the in-memory version.
#[async_trait::async_trait]
pub trait SolutionStore: Send + Sync {
    async fn get(&self, key: &str) -> Option<CacheEntry>;
    async fn set(&self, key: String, entry: CacheEntry);

    /// Atomically returns the existing entry for `key` if present; otherwise
    /// inserts `Pending(Queued)` under a single lock acquisition and returns
    /// `None` to signal "you are the caller responsible for enqueuing this
    /// key". This is the compare-and-set seam that prevents two concurrent
    /// callers from both observing a miss and both enqueuing the same new
    /// key (see `routes::post_solve`).
    async fn get_or_reserve(&self, key: &str) -> Option<CacheEntry>;

    /// Releases a `Pending(Queued)` reservation previously made by
    /// `get_or_reserve`, e.g. because the caller failed to actually enqueue
    /// the job (bounded queue full/closed). Removes the entry entirely so a
    /// later `get_or_reserve` for the same key observes a brand-new key again
    /// (`None`) and can retry the reserve-then-enqueue sequence.
    ///
    /// Only removes the entry if it is still exactly `Pending(Queued)` - if
    /// it has since moved on (e.g. a different path already set it to
    /// `Solving`/`Done`/`Failed`), this is a no-op, so we never clobber state
    /// that raced ahead of the failed caller.
    async fn release_reservation(&self, key: &str);
}

#[derive(Default)]
pub struct InMemorySolutionStore {
    inner: RwLock<HashMap<String, CacheEntry>>,
}

#[async_trait::async_trait]
impl SolutionStore for InMemorySolutionStore {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        self.inner.read().await.get(key).cloned()
    }

    async fn set(&self, key: String, entry: CacheEntry) {
        self.inner.write().await.insert(key, entry);
    }

    async fn get_or_reserve(&self, key: &str) -> Option<CacheEntry> {
        // Single write-lock acquisition spanning the whole
        // check-then-insert: only one concurrent caller can observe `None`
        // (and thus be responsible for enqueuing) for a given brand-new key.
        let mut guard = self.inner.write().await;
        if let Some(entry) = guard.get(key) {
            return Some(entry.clone());
        }
        guard.insert(key.to_string(), CacheEntry::Pending(EntryStatus::Queued));
        None
    }

    async fn release_reservation(&self, key: &str) {
        let mut guard = self.inner.write().await;
        if matches!(
            guard.get(key),
            Some(CacheEntry::Pending(EntryStatus::Queued))
        ) {
            guard.remove(key);
        }
    }
}

struct Job {
    key: String,
    spot: Spot,
}

/// Owns the bounded work queue and the shared solution store.
pub struct SolveQueue {
    store: Arc<dyn SolutionStore>,
    sender: mpsc::Sender<Job>,
}

impl SolveQueue {
    /// Spawns `worker_count` in-process tokio worker tasks pulling from a
    /// bounded channel of capacity `queue_capacity`.
    ///
    /// `solve_threads` is forwarded to every solve as `solve::solve_spot`'s
    /// `threads` parameter: `None` (the default the server wires up unless
    /// `SOLVER_THREADS` is set — see `main.rs`) preserves the historical,
    /// unconfigured behavior of running against rayon's default global pool
    /// exactly as before this parameter existed — deliberately *unchanged*,
    /// not newly conservative-by-value, because the serving box is assumed
    /// small/shared (master plan §11's VPS-plausible posture) and this
    /// parameter's job is to make oversized parallel fan-out per request
    /// *controllable* there (via `SOLVER_THREADS=1` or similar), not to
    /// silently change what the server already does. See `threads.rs` and
    /// the README's "Threading" section for the full rationale.
    pub fn spawn(
        store: Arc<dyn SolutionStore>,
        worker_count: usize,
        queue_capacity: usize,
        mem_budget_bytes: u64,
        solve_threads: Option<usize>,
    ) -> Arc<Self> {
        let (sender, receiver) = mpsc::channel::<Job>(queue_capacity);
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));

        for _ in 0..worker_count.max(1) {
            let receiver = receiver.clone();
            let store = store.clone();
            tokio::spawn(async move {
                loop {
                    let job = {
                        let mut rx = receiver.lock().await;
                        rx.recv().await
                    };
                    let Some(job) = job else {
                        break; // channel closed
                    };
                    store
                        .set(job.key.clone(), CacheEntry::Pending(EntryStatus::Solving))
                        .await;

                    let key = job.key.clone();
                    let spot = job.spot.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        crate::solve::solve_spot(&spot, &key, mem_budget_bytes, solve_threads)
                    })
                    .await;

                    let entry = match result {
                        Ok(Ok(solution)) => CacheEntry::Done(solution),
                        Ok(Err(err)) => CacheEntry::Failed(err.to_string()),
                        Err(join_err) => {
                            CacheEntry::Failed(format!("solver task panicked: {join_err}"))
                        }
                    };
                    store.set(job.key.clone(), entry).await;
                }
            });
        }

        Arc::new(Self { store, sender })
    }

    pub fn store(&self) -> &Arc<dyn SolutionStore> {
        &self.store
    }

    /// Enqueues a spot for solving. Returns `Err(())` if the bounded queue is
    /// full or closed (caller should surface this as a 503 or similar).
    ///
    /// Uses a non-blocking `try_send` (rather than `send().await`) so "queue
    /// full" is an immediate, catchable error instead of blocking the caller
    /// indefinitely. On failure, releases any `Pending(Queued)` reservation
    /// held for `key` (see `SolutionStore::release_reservation`) - otherwise
    /// a key reserved by `get_or_reserve` but never actually enqueued would be
    /// wedged at `Pending(Queued)` forever, since no worker would ever pick
    /// it up and no retry could re-reserve it.
    pub async fn enqueue(&self, key: String, spot: Spot) -> Result<(), ()> {
        match self.sender.try_send(Job {
            key: key.clone(),
            spot,
        }) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.store.release_reservation(&key).await;
                Err(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_or_reserve_first_caller_gets_none_and_reserves() {
        let store = InMemorySolutionStore::default();
        let result = store.get_or_reserve("k").await;
        assert!(
            result.is_none(),
            "first caller for a new key should see None"
        );

        // The key is now reserved as Pending(Queued) for whoever calls next.
        let entry = store.get("k").await.expect("key should be reserved");
        assert!(matches!(entry, CacheEntry::Pending(EntryStatus::Queued)));
    }

    #[tokio::test]
    async fn get_or_reserve_second_caller_sees_existing_entry_not_none() {
        let store = InMemorySolutionStore::default();
        assert!(store.get_or_reserve("k").await.is_none());

        // A second caller for the same key must observe the reservation
        // (Some(..)), never None again - otherwise it would also think it's
        // responsible for enqueuing the same key.
        let second = store.get_or_reserve("k").await;
        assert!(
            matches!(second, Some(CacheEntry::Pending(EntryStatus::Queued))),
            "second caller must see the reservation, not None"
        );
    }

    #[tokio::test]
    async fn concurrent_get_or_reserve_only_one_caller_wins_the_reservation() {
        // Regression test for the double-enqueue race: fire many concurrent
        // get_or_reserve calls at the identical brand-new key and assert
        // exactly one of them observes `None` (i.e. is responsible for
        // enqueuing). Before the fix (separate get()+set() lock
        // acquisitions), every concurrent caller could observe a miss.
        let store = Arc::new(InMemorySolutionStore::default());
        let mut handles = Vec::new();
        for _ in 0..64 {
            let store = store.clone();
            handles.push(tokio::spawn(async move {
                store.get_or_reserve("race-key").await
            }));
        }

        let mut none_count = 0;
        for handle in handles {
            if handle.await.unwrap().is_none() {
                none_count += 1;
            }
        }

        assert_eq!(
            none_count, 1,
            "exactly one concurrent caller must be responsible for enqueuing"
        );
    }

    #[tokio::test]
    async fn get_or_reserve_returns_done_entry_without_reserving() {
        let store = InMemorySolutionStore::default();
        store
            .set("k".to_string(), CacheEntry::Failed("boom".to_string()))
            .await;

        let result = store.get_or_reserve("k").await;
        assert!(matches!(result, Some(CacheEntry::Failed(msg)) if msg == "boom"));
    }

    fn test_spot() -> Spot {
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

    /// Repro for the ledgered wedge (cache.rs enqueue): reserve a key (as
    /// `post_solve` does via `get_or_reserve`), then attempt to enqueue it
    /// against a bounded queue that is completely full, so `enqueue` fails.
    /// Before the fix, the reservation (`Pending(Queued)`) was left in the
    /// store forever: no worker will ever pick up a job that was never
    /// enqueued, and a caller retrying later would see the stale
    /// `Pending(Queued)` via `get_or_reserve` and believe a solve is already
    /// in flight, instead of being told "you're responsible for enqueuing
    /// this key" again.
    ///
    /// We build the `SolveQueue` directly (bypassing `spawn`, which always
    /// starts workers that would drain the channel) with a capacity-1 channel
    /// whose receiver is never polled. The channel is first filled to
    /// capacity with an unrelated job, so the *second* `enqueue` (for the key
    /// under test) has no room and no parked receiver, and fails
    /// deterministically regardless of scheduling.
    #[tokio::test]
    async fn enqueue_failure_on_a_full_queue_releases_the_reservation() {
        let store: Arc<dyn SolutionStore> = Arc::new(InMemorySolutionStore::default());
        let (sender, _receiver) = mpsc::channel::<Job>(1);
        let queue = SolveQueue {
            store: store.clone(),
            sender,
        };

        // Fill the one and only queue slot with an unrelated job; nothing
        // ever drains `_receiver`, so the channel is now permanently full.
        queue
            .enqueue("filler-key".to_string(), test_spot())
            .await
            .expect("first enqueue fills the only slot and must succeed");

        let key = "wedge-key".to_string();

        // Reserve the key first, exactly as `post_solve` does via
        // `get_or_reserve` before calling `enqueue`.
        assert!(store.get_or_reserve(&key).await.is_none());

        let result = queue.enqueue(key.clone(), test_spot()).await;
        assert!(
            result.is_err(),
            "enqueue on a full/unpolled bounded queue must fail"
        );

        let entry = store.get(&key).await;
        assert!(
            entry.is_none(),
            "enqueue failure must release the Pending(Queued) reservation so a retry \
             re-reserves and re-enqueues instead of wedging forever (found {entry:?})"
        );
    }

    /// A stronger form of the same repro: after the failed enqueue releases
    /// the reservation, a subsequent `get_or_reserve` for the same key must
    /// again return `None` (i.e. behave exactly like a brand-new key),
    /// proving the retry path actually recovers rather than just clearing
    /// the entry into some other stuck state.
    #[tokio::test]
    async fn after_enqueue_failure_a_retry_can_re_reserve_and_succeed() {
        let store: Arc<dyn SolutionStore> = Arc::new(InMemorySolutionStore::default());
        let (sender, _receiver) = mpsc::channel::<Job>(1);
        let queue = SolveQueue {
            store: store.clone(),
            sender,
        };
        queue
            .enqueue("filler-key".to_string(), test_spot())
            .await
            .expect("first enqueue fills the only slot and must succeed");

        let key = "wedge-key-retry".to_string();
        assert!(store.get_or_reserve(&key).await.is_none());
        assert!(queue.enqueue(key.clone(), test_spot()).await.is_err());

        // Retry: get_or_reserve must again say "you're responsible" (None),
        // not "already queued" (Some(Pending(Queued))).
        let retry = store.get_or_reserve(&key).await;
        assert!(
            retry.is_none(),
            "after a released reservation, retrying get_or_reserve must again return None, \
             got {retry:?}"
        );

        // And now enqueueing against a real, working queue succeeds.
        let (sender2, mut receiver2) = mpsc::channel::<Job>(1);
        let queue2 = SolveQueue {
            store: store.clone(),
            sender: sender2,
        };
        assert!(queue2.enqueue(key.clone(), test_spot()).await.is_ok());
        let job = receiver2.recv().await.expect("job should be enqueued");
        assert_eq!(job.key, key);
    }
}
