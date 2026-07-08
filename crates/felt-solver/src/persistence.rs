//! Disk-backed `SolutionStore`: content-addressed storage behind the same
//! trait seam `cache.rs` documents as the Phase 2 persistence hook.
//!
//! Layout under `data_dir`:
//! ```text
//! <data_dir>/
//!   solutions/<key>.json   one file per terminal (Done/Failed) entry
//!   index.json             key -> IndexEntry, a small summary for fast
//!                          startup enumeration/resumability checks without
//!                          reading every solution file
//! ```
//!
//! Only terminal entries (`Done`, `Failed`) are ever written to disk.
//! `Pending` is inherently in-process/transient - no worker survives a
//! restart to finish a `Pending` job, so persisting it would just leave a
//! stale, un-resolvable reservation on disk forever (a disk-level echo of
//! the ledgered wedge fixed in `cache.rs`). On startup, the index and every
//! referenced solution file are loaded into an in-memory map that then
//! serves all reads exactly like `InMemorySolutionStore`; writes update both
//! the in-memory map and disk.
//!
//! Configured via `SOLVER_DATA_DIR`: unset means in-memory only (current
//! behavior, see `main.rs`).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::cache::{CacheEntry, EntryStatus, SolutionStore};
use crate::solve::Solution;

const SOLUTIONS_DIR: &str = "solutions";
const INDEX_FILE: &str = "index.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum IndexStatus {
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexEntry {
    status: IndexStatus,
}

/// On-disk representation of a terminal entry, written to
/// `solutions/<key>.json`. `Done` stores the full `Solution`; `Failed` stores
/// just the error message (there is no `Solution` to persist).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum StoredEntry {
    Done { solution: Solution },
    Failed { message: String },
}

impl From<StoredEntry> for CacheEntry {
    fn from(stored: StoredEntry) -> Self {
        match stored {
            StoredEntry::Done { solution } => CacheEntry::Done(solution),
            StoredEntry::Failed { message } => CacheEntry::Failed(message),
        }
    }
}

/// A `CacheEntry` that failed to convert to a `StoredEntry` because it isn't
/// a terminal state (`Pending`) - the caller (`set`) should simply skip
/// persisting in that case.
struct NotTerminal;

impl TryFrom<&CacheEntry> for StoredEntry {
    type Error = NotTerminal;

    fn try_from(entry: &CacheEntry) -> Result<Self, Self::Error> {
        match entry {
            CacheEntry::Done(solution) => Ok(StoredEntry::Done {
                solution: solution.clone(),
            }),
            CacheEntry::Failed(message) => Ok(StoredEntry::Failed {
                message: message.clone(),
            }),
            CacheEntry::Pending(_) => Err(NotTerminal),
        }
    }
}

fn index_status(entry: &CacheEntry) -> Option<IndexStatus> {
    match entry {
        CacheEntry::Done(_) => Some(IndexStatus::Done),
        CacheEntry::Failed(_) => Some(IndexStatus::Failed),
        CacheEntry::Pending(_) => None,
    }
}

/// A disk-backed `SolutionStore`. Terminal entries are content-addressed at
/// `<data_dir>/solutions/<key>.json`; a small `<data_dir>/index.json` tracks
/// which keys exist and their status for fast startup loading and external
/// resumability checks (see the `batch` CLI subcommand).
pub struct DiskSolutionStore {
    data_dir: PathBuf,
    inner: RwLock<HashMap<String, CacheEntry>>,
    // Serializes the index.json read-modify-write sequence in `persist`
    // across concurrent `set` calls (e.g. `SolveQueue`'s >1 workers each
    // finishing a solve around the same time). Without this, two concurrent
    // `persist` calls can both `load_index`, each add their own key, and the
    // second `write_atomic` clobbers the first's addition - a classic lost
    // update. `self.inner`'s `RwLock` does NOT protect this: the index
    // read-modify-write is disk I/O, not a map mutation, and `persist` runs
    // before `inner`'s write lock is even taken in `set`.
    index_write_lock: tokio::sync::Mutex<()>,
}

fn solution_path(data_dir: &Path, key: &str) -> PathBuf {
    data_dir.join(SOLUTIONS_DIR).join(format!("{key}.json"))
}

fn index_path(data_dir: &Path) -> PathBuf {
    data_dir.join(INDEX_FILE)
}

impl DiskSolutionStore {
    /// Opens (creating if absent) a disk-backed store rooted at `data_dir`,
    /// loading any existing index + solution files into memory. This is the
    /// "loaded at startup" half of the persistence requirement.
    pub async fn open(data_dir: impl Into<PathBuf>) -> io::Result<Self> {
        let data_dir = data_dir.into();
        tokio::fs::create_dir_all(data_dir.join(SOLUTIONS_DIR)).await?;

        let index = load_index(&data_dir).await?;
        let mut inner = HashMap::with_capacity(index.len());

        for (key, index_entry) in &index {
            let path = solution_path(&data_dir, key);
            match tokio::fs::read(&path).await {
                Ok(bytes) => match serde_json::from_slice::<StoredEntry>(&bytes) {
                    Ok(stored) => {
                        inner.insert(key.clone(), stored.into());
                    }
                    Err(err) => {
                        tracing::warn!(
                            key,
                            path = %path.display(),
                            error = %err,
                            "skipping unreadable solution file at startup",
                        );
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        key,
                        path = %path.display(),
                        error = %err,
                        indexed_status = ?index_entry.status,
                        "index references a solution file that could not be read; skipping",
                    );
                }
            }
        }

        Ok(Self {
            data_dir,
            inner: RwLock::new(inner),
            index_write_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Number of terminal entries currently loaded (used by tests/summaries).
    pub async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Persists a terminal entry to disk (content-addressed file + index
    /// update). No-op for `Pending` entries. Writes are "write-to-temp-file,
    /// then rename" so a crash mid-write never leaves a half-written
    /// solution file or index behind.
    async fn persist(&self, key: &str, entry: &CacheEntry) -> io::Result<()> {
        let Ok(stored) = StoredEntry::try_from(entry) else {
            return Ok(()); // Pending: nothing to persist.
        };

        let bytes = serde_json::to_vec_pretty(&stored).map_err(io::Error::other)?;
        write_atomic(&solution_path(&self.data_dir, key), &bytes).await?;

        // Serialize the index.json read-modify-write across concurrent
        // `persist` calls (see `index_write_lock`'s doc comment) - otherwise
        // two solves completing around the same time can race: both read
        // the same base index, each add their own key, and the second
        // `write_atomic` clobbers the first's addition, silently losing that
        // key from the index (its solution file still exists on disk, but
        // `open()` at the next restart won't know to load it).
        let _guard = self.index_write_lock.lock().await;
        let mut index = load_index(&self.data_dir).await.unwrap_or_default();
        if let Some(status) = index_status(entry) {
            index.insert(key.to_string(), IndexEntry { status });
        }
        let index_bytes = serde_json::to_vec_pretty(&index).map_err(io::Error::other)?;
        write_atomic(&index_path(&self.data_dir), &index_bytes).await?;

        Ok(())
    }
}

async fn load_index(data_dir: &Path) -> io::Result<HashMap<String, IndexEntry>> {
    let path = index_path(data_dir);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            if bytes.is_empty() {
                return Ok(HashMap::new());
            }
            serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(err) => Err(err),
    }
}

/// Writes `bytes` to `path` via a sibling temp file + rename, so concurrent
/// readers (or a process crash) never observe a partially-written file.
async fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp_path = path.with_extension(format!(
        "{}.tmp-{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or("json"),
        uuid::Uuid::new_v4()
    ));
    tokio::fs::write(&tmp_path, bytes).await?;
    tokio::fs::rename(&tmp_path, path).await?;
    Ok(())
}

#[async_trait::async_trait]
impl SolutionStore for DiskSolutionStore {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        self.inner.read().await.get(key).cloned()
    }

    async fn set(&self, key: String, entry: CacheEntry) {
        if let Err(err) = self.persist(&key, &entry).await {
            tracing::error!(key, error = %err, "failed to persist solution to disk");
        }
        self.inner.write().await.insert(key, entry);
    }

    async fn get_or_reserve(&self, key: &str) -> Option<CacheEntry> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn unique_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("felt-solver-test-{label}-{}", uuid::Uuid::new_v4()))
    }

    fn done_solution(key: &str) -> Solution {
        Solution {
            key: key.to_string(),
            tree_config_version: 1,
            solver_version: "test-version".to_string(),
            exploitability_pct_pot: 0.1,
            actions: vec!["check".to_string(), "bet_66".to_string()],
            strategy: std::collections::BTreeMap::from([("AhAs".to_string(), vec![0.5, 0.5])]),
            evs_bb: std::collections::BTreeMap::from([("AhAs".to_string(), vec![1.0, 2.0])]),
        }
    }

    #[tokio::test]
    async fn fresh_data_dir_starts_empty() {
        let dir = unique_temp_dir("fresh");
        let store = DiskSolutionStore::open(&dir).await.unwrap();
        assert!(store.is_empty().await);
        assert!(store.get("nope").await.is_none());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn set_done_then_get_round_trips_within_the_same_process() {
        let dir = unique_temp_dir("roundtrip-same-process");
        let store = DiskSolutionStore::open(&dir).await.unwrap();

        let solution = done_solution("k1");
        store
            .set("k1".to_string(), CacheEntry::Done(solution.clone()))
            .await;

        let entry = store.get("k1").await.expect("entry should exist");
        match entry {
            CacheEntry::Done(got) => {
                assert_eq!(got.key, solution.key);
                assert_eq!(got.strategy, solution.strategy);
                assert_eq!(got.evs_bb, solution.evs_bb);
            }
            other => panic!("expected Done, got {other:?}"),
        }

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The core persistence requirement: round-trip through a simulated
    /// restart. We write via one `DiskSolutionStore` instance, drop it
    /// entirely (simulating process exit), then `open` a brand-new instance
    /// against the same `data_dir` and confirm the solution is loaded.
    #[tokio::test]
    async fn round_trips_across_a_simulated_restart() {
        let dir = unique_temp_dir("restart");

        {
            let store = DiskSolutionStore::open(&dir).await.unwrap();
            store
                .set(
                    "restart-key".to_string(),
                    CacheEntry::Done(done_solution("restart-key")),
                )
                .await;
            store
                .set(
                    "restart-key-failed".to_string(),
                    CacheEntry::Failed("over budget".to_string()),
                )
                .await;
            // A Pending entry must NOT survive the simulated restart.
            store
                .set(
                    "restart-key-pending".to_string(),
                    CacheEntry::Pending(EntryStatus::Solving),
                )
                .await;
        } // store dropped here - simulates process exit.

        let reopened = DiskSolutionStore::open(&dir).await.unwrap();

        let done = reopened
            .get("restart-key")
            .await
            .expect("done entry should survive restart");
        assert!(matches!(done, CacheEntry::Done(s) if s.key == "restart-key"));

        let failed = reopened
            .get("restart-key-failed")
            .await
            .expect("failed entry should survive restart");
        assert!(matches!(failed, CacheEntry::Failed(msg) if msg == "over budget"));

        assert!(
            reopened.get("restart-key-pending").await.is_none(),
            "a Pending entry must not be persisted/survive a restart"
        );

        assert_eq!(
            reopened.len().await,
            2,
            "only the two terminal entries persisted"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn get_or_reserve_and_release_reservation_behave_like_in_memory_store() {
        let dir = unique_temp_dir("reserve");
        let store = DiskSolutionStore::open(&dir).await.unwrap();

        assert!(store.get_or_reserve("new-key").await.is_none());
        let second = store.get_or_reserve("new-key").await;
        assert!(matches!(
            second,
            Some(CacheEntry::Pending(EntryStatus::Queued))
        ));

        store.release_reservation("new-key").await;
        assert!(
            store.get("new-key").await.is_none(),
            "released reservation should be gone"
        );
        assert!(
            store.get_or_reserve("new-key").await.is_none(),
            "after release, get_or_reserve should treat the key as brand new again"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn a_reserved_but_never_persisted_key_does_not_survive_restart() {
        // Pending is never written to disk, so even without an explicit
        // release, a reservation simply vanishes across a restart - the
        // in-memory-only nature of Pending is itself a restart-safety
        // property (no stale in-flight state resurrected on disk).
        let dir = unique_temp_dir("reserve-restart");
        {
            let store = DiskSolutionStore::open(&dir).await.unwrap();
            assert!(store.get_or_reserve("k").await.is_none());
        }

        let reopened = DiskSolutionStore::open(&dir).await.unwrap();
        assert!(reopened.get("k").await.is_none());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn index_and_solution_file_exist_on_disk_content_addressed_by_key() {
        let dir = unique_temp_dir("content-addressed");
        let store = DiskSolutionStore::open(&dir).await.unwrap();
        store
            .set(
                "addr-key".to_string(),
                CacheEntry::Done(done_solution("addr-key")),
            )
            .await;

        let solution_file = dir.join("solutions").join("addr-key.json");
        assert!(
            tokio::fs::try_exists(&solution_file).await.unwrap(),
            "expected content-addressed file at {}",
            solution_file.display()
        );

        let index_file = dir.join("index.json");
        assert!(tokio::fs::try_exists(&index_file).await.unwrap());
        let index_bytes = tokio::fs::read(&index_file).await.unwrap();
        let index: HashMap<String, IndexEntry> = serde_json::from_slice(&index_bytes).unwrap();
        assert_eq!(index.get("addr-key").unwrap().status, IndexStatus::Done);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn overwriting_a_key_updates_disk_and_reload_sees_the_latest_value() {
        let dir = unique_temp_dir("overwrite");
        {
            let store = DiskSolutionStore::open(&dir).await.unwrap();
            store
                .set(
                    "flip".to_string(),
                    CacheEntry::Failed("first attempt failed".to_string()),
                )
                .await;
            // Simulate a later successful resolve of the same key.
            store
                .set("flip".to_string(), CacheEntry::Done(done_solution("flip")))
                .await;
        }

        let reopened = DiskSolutionStore::open(&dir).await.unwrap();
        let entry = reopened.get("flip").await.expect("entry should exist");
        assert!(
            matches!(entry, CacheEntry::Done(_)),
            "reload must reflect the latest write, not a stale earlier one"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Repro for the index.json lost-update race: `SolveQueue` runs multiple
    /// worker tasks (`DEFAULT_WORKERS = 2`, see `lib.rs`) that each call
    /// `SolutionStore::set` on their own key when a solve completes, fully
    /// concurrently. Before the fix, `persist`'s index read-modify-write
    /// (`load_index` -> mutate -> `write_atomic`) had no lock serializing it
    /// across calls: two concurrent `set`s could both load the same base
    /// index, each add their own key, and the second `write_atomic` would
    /// clobber the first's addition - losing that key from `index.json`
    /// forever (its solution file still exists on disk, but `open()` only
    /// loads keys `index.json` references, so the entry is invisible after a
    /// restart despite having "completed" successfully).
    ///
    /// Fires many concurrent `set` calls for distinct keys and confirms every
    /// single one survives a simulated restart - if even one is missing,
    /// the lost-update race reproduced.
    #[tokio::test]
    async fn concurrent_sets_do_not_lose_index_entries() {
        let dir = unique_temp_dir("concurrent-sets");
        let store = Arc::new(DiskSolutionStore::open(&dir).await.unwrap());

        const N: usize = 32;
        let mut handles = Vec::new();
        for i in 0..N {
            let store = store.clone();
            handles.push(tokio::spawn(async move {
                let key = format!("concurrent-key-{i}");
                store
                    .set(
                        key,
                        CacheEntry::Done(done_solution(&format!("concurrent-key-{i}"))),
                    )
                    .await;
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        // Drop the original store and reopen fresh from disk - this is the
        // real assertion: every key's *index* entry must have survived, not
        // just its in-memory map entry (which never raced in the first
        // place - `inner` is behind its own RwLock).
        drop(store);
        let reopened = DiskSolutionStore::open(&dir).await.unwrap();

        let mut missing = Vec::new();
        for i in 0..N {
            let key = format!("concurrent-key-{i}");
            if reopened.get(&key).await.is_none() {
                missing.push(key);
            }
        }

        assert!(
            missing.is_empty(),
            "lost {} of {N} keys from index.json to a concurrent-write race: {missing:?}",
            missing.len()
        );
        assert_eq!(
            reopened.len().await,
            N,
            "every concurrently-set key must be loadable after a restart"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
