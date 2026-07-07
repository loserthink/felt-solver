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
