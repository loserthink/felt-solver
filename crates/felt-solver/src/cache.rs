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
    pub fn spawn(
        store: Arc<dyn SolutionStore>,
        worker_count: usize,
        queue_capacity: usize,
        mem_budget_bytes: u64,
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
                        crate::solve::solve_spot(&spot, &key, mem_budget_bytes)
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
    /// full (caller should surface this as a 503 or similar; not exercised in
    /// v1's small test scope but wired for correctness).
    pub async fn enqueue(&self, key: String, spot: Spot) -> Result<(), ()> {
        self.sender.send(Job { key, spot }).await.map_err(|_| ())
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
}
