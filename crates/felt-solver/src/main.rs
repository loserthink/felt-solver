use std::sync::Arc;

use felt_solver::cache::{InMemorySolutionStore, SolveQueue};
use felt_solver::routes::{self, AppState};
use felt_solver::{DEFAULT_MEM_BUDGET_BYTES, DEFAULT_QUEUE_CAPACITY, DEFAULT_WORKERS};

const DEFAULT_PORT: u16 = 8080;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mem_budget_bytes: u64 = std::env::var("SOLVER_MEM_BUDGET_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MEM_BUDGET_BYTES);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT);

    let store = Arc::new(InMemorySolutionStore::default());
    let queue = SolveQueue::spawn(
        store,
        DEFAULT_WORKERS,
        DEFAULT_QUEUE_CAPACITY,
        mem_budget_bytes,
    );

    let app = routes::router(AppState { queue });

    let addr = format!("0.0.0.0:{port}");
    tracing::info!(%addr, mem_budget_bytes, "felt-solver starting");

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("failed to bind listener");
    axum::serve(listener, app).await.expect("server error");
}
