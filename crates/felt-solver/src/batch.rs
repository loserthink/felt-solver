//! Batch solve CLI logic (the Solve Library seeder, master plan §4.2).
//!
//! Reads a JSON list of `Spot`s, solves each within the memory budget
//! (skip-with-log when over budget, per ADR-003's posture of "reject rather
//! than silently downgrade or OOM"), and persists results through a
//! `DiskSolutionStore`. Resumable: a spot whose key is already present on
//! disk (Done or Failed) is skipped without re-solving.
//!
//! This module is deliberately decoupled from `main.rs`'s argument parsing
//! (see `BatchArgs`) so it's directly unit-testable without going through a
//! subprocess.

use std::path::Path;
use std::time::Instant;

use serde::Deserialize;

use crate::cache::{CacheEntry, SolutionStore};
use crate::persistence::DiskSolutionStore;
use crate::solve::{self, SolveError};
use crate::spot::{self, Spot};

/// One entry in a `--configs` JSON file: a `Spot` plus a human-readable
/// label purely for progress output (not part of the solve key).
#[derive(Debug, Clone, Deserialize)]
pub struct BatchSpotConfig {
    /// Free-text label for progress/log lines, e.g. `"Kd7c2s"` or
    /// `"srp-btnvbb-20bb-flop-01"`. Not solved on, not persisted, not part of
    /// the cache key - purely a human-readable handle for the summary.
    #[serde(default)]
    pub label: Option<String>,
    #[serde(flatten)]
    pub spot: Spot,
}

/// Outcome of attempting a single spot in a batch run.
#[derive(Debug, Clone, PartialEq)]
pub enum SpotOutcome {
    /// Solved fresh this run; carries the achieved exploitability for the
    /// summary's stats.
    Solved { exploitability_pct_pot: f64 },
    /// Key was already present on disk from a prior run (resumability).
    AlreadyPresent,
    /// Over the memory budget; skipped per ADR-003 (logged, not fatal).
    SkippedOverBudget {
        measured_bytes: u64,
        budget_bytes: u64,
    },
    /// Any other solve failure (unplayable line, internal error, etc).
    Failed { message: String },
}

/// Aggregate result of a full batch run.
#[derive(Debug, Clone, Default)]
pub struct BatchSummary {
    pub total: usize,
    pub solved: usize,
    pub already_present: usize,
    pub skipped_over_budget: usize,
    pub failed: usize,
    pub exploitabilities: Vec<f64>,
    pub wall_time: std::time::Duration,
    /// Per-spot detail, in input order, for verbose reporting.
    pub entries: Vec<(String, SpotOutcome)>,
}

impl BatchSummary {
    pub fn exploitability_stats(&self) -> Option<(f64, f64, f64)> {
        if self.exploitabilities.is_empty() {
            return None;
        }
        let min = self
            .exploitabilities
            .iter()
            .cloned()
            .fold(f64::INFINITY, f64::min);
        let max = self
            .exploitabilities
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        let mean = self.exploitabilities.iter().sum::<f64>() / self.exploitabilities.len() as f64;
        Some((min, max, mean))
    }

    /// Renders the human-readable progress summary printed at the end of a
    /// batch run.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "batch complete: {} total, {} solved, {} already-present (resumed), \
             {} skipped (over budget), {} failed\n",
            self.total, self.solved, self.already_present, self.skipped_over_budget, self.failed
        ));
        out.push_str(&format!(
            "wall time: {:.2}s\n",
            self.wall_time.as_secs_f64()
        ));
        if let Some((min, max, mean)) = self.exploitability_stats() {
            out.push_str(&format!(
                "exploitability_pct_pot over {} newly-solved spot(s): min={min:.4} max={max:.4} mean={mean:.4}\n",
                self.exploitabilities.len()
            ));
        }
        out
    }
}

fn label_for(config: &BatchSpotConfig, key: &str) -> String {
    config
        .label
        .clone()
        .unwrap_or_else(|| format!("{}...", &key[..12.min(key.len())]))
}

/// Loads a `--configs` JSON file: a top-level JSON array of `BatchSpotConfig`
/// (a `Spot`'s fields plus an optional `label`).
pub async fn load_configs(path: &Path) -> std::io::Result<Vec<BatchSpotConfig>> {
    let bytes = tokio::fs::read(path).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Runs a full batch: solves every config not already on disk, persisting
/// each result as it completes (so a crash partway through loses no prior
/// progress - the next run resumes from whatever's already on disk).
///
/// `threads` sizes the rayon pool each spot's CFR loop runs against (see
/// `crate::threads`); `None` runs against whatever pool is already current
/// (rayon's default global pool). The CLI (`main.rs`) always passes
/// `Some(n)`, defaulting to this machine's full available parallelism -
/// `None` remains reachable here for direct callers (e.g. tests) that want
/// the historical unconfigured behavior.
pub async fn run_batch(
    configs: Vec<BatchSpotConfig>,
    store: &DiskSolutionStore,
    mem_budget_bytes: u64,
    threads: Option<usize>,
) -> BatchSummary {
    let start = Instant::now();
    let mut summary = BatchSummary {
        total: configs.len(),
        ..Default::default()
    };

    for config in configs {
        let label = {
            let key = crate::key::solve_key(&config.spot);
            label_for(&config, &key)
        };

        let outcome = run_one(&config.spot, store, mem_budget_bytes, threads).await;

        match &outcome {
            SpotOutcome::Solved {
                exploitability_pct_pot,
            } => {
                summary.solved += 1;
                summary.exploitabilities.push(*exploitability_pct_pot);
                tracing::info!(label, exploitability_pct_pot, "batch: solved");
            }
            SpotOutcome::AlreadyPresent => {
                summary.already_present += 1;
                tracing::info!(label, "batch: already present on disk, skipping (resumed)");
            }
            SpotOutcome::SkippedOverBudget {
                measured_bytes,
                budget_bytes,
            } => {
                summary.skipped_over_budget += 1;
                tracing::warn!(
                    label,
                    measured_bytes,
                    budget_bytes,
                    "batch: skipped, over memory budget"
                );
            }
            SpotOutcome::Failed { message } => {
                summary.failed += 1;
                tracing::error!(label, message, "batch: failed");
            }
        }

        summary.entries.push((label, outcome));
    }

    summary.wall_time = start.elapsed();
    summary
}

/// Solves (or skips/resumes) a single spot, persisting the result to `store`
/// on completion. Returns the `SpotOutcome` for the caller's summary.
async fn run_one(
    spot: &Spot,
    store: &DiskSolutionStore,
    mem_budget_bytes: u64,
    threads: Option<usize>,
) -> SpotOutcome {
    if let Err(validation_err) = spot::validate(spot) {
        let message = format!("{}: {}", validation_err.field, validation_err.message);
        return SpotOutcome::Failed { message };
    }

    let key = crate::key::solve_key(spot);

    // Resumability: a terminal entry already on disk (loaded into `store` at
    // `open()`-time) means a previous run already handled this exact key.
    if let Some(entry) = store.get(&key).await {
        return match entry {
            CacheEntry::Done(_) | CacheEntry::Failed(_) => SpotOutcome::AlreadyPresent,
            // Pending should never be loaded from disk (persistence.rs never
            // persists it), but guard anyway: treat as "not yet resolved,
            // solve now" rather than skipping.
            CacheEntry::Pending(_) => {
                solve_and_persist(spot, &key, store, mem_budget_bytes, threads).await
            }
        };
    }

    solve_and_persist(spot, &key, store, mem_budget_bytes, threads).await
}

async fn solve_and_persist(
    spot: &Spot,
    key: &str,
    store: &DiskSolutionStore,
    mem_budget_bytes: u64,
    threads: Option<usize>,
) -> SpotOutcome {
    let spot = spot.clone();
    let key_owned = key.to_string();
    let result = tokio::task::spawn_blocking(move || {
        solve::solve_spot(&spot, &key_owned, mem_budget_bytes, threads)
    })
    .await;

    match result {
        Ok(Ok(solution)) => {
            let exploitability_pct_pot = solution.exploitability_pct_pot;
            store.set(key.to_string(), CacheEntry::Done(solution)).await;
            SpotOutcome::Solved {
                exploitability_pct_pot,
            }
        }
        Ok(Err(SolveError::OverBudget {
            measured_bytes,
            budget_bytes,
        })) => {
            // ADR-003 posture: skip-with-log, do not persist an entry at all
            // (not Done, not Failed) - an over-budget result today may
            // become solvable under a larger future budget or narrower
            // ranges, and shouldn't count as a permanent "failed" verdict on
            // this key. It will simply be retried (not skipped as
            // already-present) on a future batch run.
            SpotOutcome::SkippedOverBudget {
                measured_bytes,
                budget_bytes,
            }
        }
        Ok(Err(other_err)) => {
            let message = other_err.to_string();
            store
                .set(key.to_string(), CacheEntry::Failed(message.clone()))
                .await;
            SpotOutcome::Failed { message }
        }
        Err(join_err) => {
            let message = format!("solver task panicked: {join_err}");
            store
                .set(key.to_string(), CacheEntry::Failed(message.clone()))
                .await;
            SpotOutcome::Failed { message }
        }
    }
}

/// CLI-facing entry point: opens the disk store at `data_dir`, loads
/// `configs_path`, runs the batch, and returns the summary. Split out from
/// `main.rs` purely so integration tests can call it directly without
/// spawning a subprocess.
pub async fn run_batch_cli(
    configs_path: &Path,
    data_dir: &Path,
    mem_budget_bytes: u64,
    threads: Option<usize>,
) -> std::io::Result<BatchSummary> {
    let configs = load_configs(configs_path).await?;
    let store = DiskSolutionStore::open(data_dir).await?;
    Ok(run_batch(configs, &store, mem_budget_bytes, threads).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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

    fn unique_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "felt-solver-batch-test-{label}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    #[tokio::test]
    async fn solves_a_small_batch_and_persists_results() {
        let dir = unique_temp_dir("small-batch");
        let store = DiskSolutionStore::open(&dir).await.unwrap();

        let configs = vec![
            BatchSpotConfig {
                label: Some("turn-1".to_string()),
                spot: spot("Kd7c2s9h", "", 100),
            },
            BatchSpotConfig {
                label: Some("river-1".to_string()),
                spot: spot("Kd7c2s9h4d", "", 100),
            },
        ];

        let summary = run_batch(configs, &store, 4 * 1024 * 1024 * 1024, Some(2)).await;

        assert_eq!(summary.total, 2);
        assert_eq!(summary.solved, 2);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.skipped_over_budget, 0);
        assert_eq!(summary.already_present, 0);
        assert_eq!(summary.exploitabilities.len(), 2);

        // Both should now be persisted and loadable by a fresh store handle.
        let reopened = DiskSolutionStore::open(&dir).await.unwrap();
        assert_eq!(reopened.len().await, 2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn resumable_batch_skips_keys_already_on_disk() {
        let dir = unique_temp_dir("resumable");
        let configs = vec![BatchSpotConfig {
            label: Some("turn-1".to_string()),
            spot: spot("Kd7c2s9h", "", 100),
        }];

        // First run: solves it for real.
        {
            let store = DiskSolutionStore::open(&dir).await.unwrap();
            let summary = run_batch(configs.clone(), &store, 4 * 1024 * 1024 * 1024, Some(2)).await;
            assert_eq!(summary.solved, 1);
            assert_eq!(summary.already_present, 0);
        }

        // Second run against the same data_dir (simulating a resumed/rerun
        // batch job): must skip via the already-on-disk key, not re-solve.
        {
            let store = DiskSolutionStore::open(&dir).await.unwrap();
            let summary = run_batch(configs, &store, 4 * 1024 * 1024 * 1024, Some(2)).await;
            assert_eq!(
                summary.solved, 0,
                "must not re-solve an already-persisted key"
            );
            assert_eq!(summary.already_present, 1);
        }

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn over_budget_spot_is_skipped_not_failed_and_not_persisted() {
        let dir = unique_temp_dir("over-budget");
        let store = DiskSolutionStore::open(&dir).await.unwrap();

        // Tiny budget forces rejection even for the smallest tree (mirrors
        // solve.rs's own `over_budget_spot_is_rejected_with_explicit_numbers`
        // test).
        let configs = vec![BatchSpotConfig {
            label: Some("too-big".to_string()),
            spot: spot("Kd7c2s", "", 100),
        }];

        let summary = run_batch(configs, &store, 1024, Some(2)).await;
        assert_eq!(summary.solved, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.skipped_over_budget, 1);

        // Not persisted at all (neither Done nor Failed) - it should be
        // retried, not treated as a permanent verdict, on the next run.
        assert!(store.is_empty().await);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn invalid_spot_is_reported_as_failed_not_solved() {
        let dir = unique_temp_dir("invalid");
        let store = DiskSolutionStore::open(&dir).await.unwrap();

        let mut bad = spot("Kd7c2s9h", "", 100);
        bad.stack_bucket_bb = 75; // not in {20,40,60,100,150}

        let configs = vec![BatchSpotConfig {
            label: None,
            spot: bad,
        }];

        let summary = run_batch(configs, &store, 4 * 1024 * 1024 * 1024, Some(2)).await;
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.solved, 0);
        assert!(summary.entries[0].1 == SpotOutcome::Failed {
            message: "stack_bucket_bb: unknown stack bucket 75; must be one of [20, 40, 60, 100, 150]".to_string()
        } || matches!(&summary.entries[0].1, SpotOutcome::Failed { message } if message.contains("stack_bucket_bb")));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn summary_render_includes_counts_and_exploitability_stats() {
        let dir = unique_temp_dir("render");
        let store = DiskSolutionStore::open(&dir).await.unwrap();
        let configs = vec![BatchSpotConfig {
            label: Some("river-1".to_string()),
            spot: spot("Kd7c2s9h4d", "", 100),
        }];
        let summary = run_batch(configs, &store, 4 * 1024 * 1024 * 1024, Some(2)).await;
        let rendered = summary.render();
        assert!(rendered.contains("1 solved"));
        assert!(rendered.contains("wall time"));
        assert!(rendered.contains("exploitability_pct_pot"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn load_configs_reads_a_json_array_with_labels() {
        let dir = unique_temp_dir("load-configs");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let configs_path = dir.join("configs.json");
        let json = serde_json::json!([
            {
                "label": "example-1",
                "variant": "NLHE",
                "pot_type": "srp",
                "position_pair": "BTNvBB",
                "stack_bucket_bb": 20,
                "board": "Kd7c2s9h",
                "line": "",
                "tree_config_version": 1
            }
        ]);
        tokio::fs::write(&configs_path, serde_json::to_vec_pretty(&json).unwrap())
            .await
            .unwrap();

        let configs = load_configs(&configs_path).await.unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].label.as_deref(), Some("example-1"));
        assert_eq!(configs[0].spot.stack_bucket_bb, 20);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
