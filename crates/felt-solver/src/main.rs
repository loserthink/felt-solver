use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};

use felt_solver::cache::{InMemorySolutionStore, SolutionStore, SolveQueue};
use felt_solver::persistence::DiskSolutionStore;
use felt_solver::routes::{self, AppState};
use felt_solver::{DEFAULT_MEM_BUDGET_BYTES, DEFAULT_QUEUE_CAPACITY, DEFAULT_WORKERS};

const DEFAULT_PORT: u16 = 8080;

/// felt-solver: the public AGPL postflop GTO solve HTTP service, plus a
/// `batch` subcommand for offline Solve Library precompute jobs.
#[derive(Parser, Debug)]
#[command(name = "felt-solver", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Batch-solve a JSON list of Spots against a disk-backed store,
    /// resuming (skipping already-persisted keys) across reruns. See
    /// README.md "Batch solve CLI" for the config file shape and an example
    /// seed set.
    Batch {
        /// Path to a JSON file containing an array of Spot configs (each
        /// entry is a Spot's fields plus an optional "label").
        #[arg(long)]
        configs: PathBuf,

        /// Directory to persist solved results under (content-addressed
        /// `solutions/<key>.json` + `index.json`); also used to skip
        /// already-solved keys on a rerun.
        #[arg(long)]
        data_dir: PathBuf,

        /// Compressed-memory budget per solve, in bytes. Defaults to
        /// `SOLVER_MEM_BUDGET_BYTES` if set, else the same 4 GiB default the
        /// server uses.
        #[arg(long)]
        mem_budget_bytes: Option<u64>,

        /// Size of the rayon thread pool each solve's CFR loop runs against
        /// (see `felt_solver::threads`). Defaults to this machine's
        /// available parallelism (`std::thread::available_parallelism()`,
        /// physical core count on non-SMT hardware such as Apple Silicon) -
        /// i.e. batch mode uses every core by default, since Solve Library
        /// precompute runs are dedicated/unattended jobs on a build machine,
        /// not a shared serving box. This was *already* rayon's own default
        /// behavior before this flag existed (the `rayon` feature is on by
        /// default for the vendored solver and nothing previously
        /// constrained its global pool) - `--threads` makes that choice
        /// explicit and overridable per run instead of an unconfigured
        /// implicit default. Pass `--threads 1` for an effectively
        /// single-threaded run (e.g. to isolate a timing/CPU-contention
        /// question on a shared machine).
        #[arg(long)]
        threads: Option<usize>,
    },
}

fn mem_budget_from_env() -> u64 {
    std::env::var("SOLVER_MEM_BUDGET_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MEM_BUDGET_BYTES)
}

/// The server's solve-thread override, read from `SOLVER_THREADS`. Unset
/// (`None`) by default - deliberately conservative, since the serving box is
/// assumed small/shared (master plan §11); this preserves the exact behavior
/// the server had before `--threads`/`SOLVER_THREADS` existed (every solve
/// runs against rayon's default global pool, sized to all logical cores the
/// first time it's touched). Set `SOLVER_THREADS=1` to actually constrain a
/// small serving box to one thread per solve, or any other explicit size.
fn solver_threads_from_env() -> Option<usize> {
    std::env::var("SOLVER_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Some(Command::Batch {
            configs,
            data_dir,
            mem_budget_bytes,
            threads,
        }) => {
            run_batch_command(
                configs,
                data_dir,
                mem_budget_bytes.unwrap_or_else(mem_budget_from_env),
                threads.unwrap_or_else(felt_solver::threads::default_batch_threads),
            )
            .await
        }
        None => run_server().await,
    }
}

async fn run_batch_command(
    configs: PathBuf,
    data_dir: PathBuf,
    mem_budget_bytes: u64,
    threads: usize,
) {
    tracing::info!(
        configs = %configs.display(),
        data_dir = %data_dir.display(),
        mem_budget_bytes,
        threads,
        "felt-solver batch starting"
    );

    match felt_solver::batch::run_batch_cli(&configs, &data_dir, mem_budget_bytes, Some(threads))
        .await
    {
        Ok(summary) => {
            print!("{}", summary.render());
            if summary.failed > 0 {
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("batch run failed: {err}");
            std::process::exit(1);
        }
    }
}

async fn run_server() {
    let mem_budget_bytes = mem_budget_from_env();
    let solve_threads = solver_threads_from_env();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT);

    let data_dir = std::env::var("SOLVER_DATA_DIR").ok();

    let store: Arc<dyn SolutionStore> = match &data_dir {
        Some(dir) => match DiskSolutionStore::open(dir).await {
            Ok(store) => {
                tracing::info!(data_dir = %dir, "felt-solver: loaded disk-backed solution store");
                Arc::new(store)
            }
            Err(err) => {
                tracing::error!(data_dir = %dir, error = %err, "failed to open SOLVER_DATA_DIR, falling back to in-memory store");
                Arc::new(InMemorySolutionStore::default())
            }
        },
        None => Arc::new(InMemorySolutionStore::default()),
    };

    let queue = SolveQueue::spawn(
        store,
        DEFAULT_WORKERS,
        DEFAULT_QUEUE_CAPACITY,
        mem_budget_bytes,
        solve_threads,
    );

    let app = routes::router(AppState { queue });

    let addr = format!("0.0.0.0:{port}");
    tracing::info!(%addr, mem_budget_bytes, solve_threads = ?solve_threads, persistence = data_dir.is_some(), "felt-solver starting");

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("failed to bind listener");
    axum::serve(listener, app).await.expect("server error");
}
