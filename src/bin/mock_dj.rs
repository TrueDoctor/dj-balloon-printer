//! Minimal mock of DomJudge's balloon API for end-to-end testing of the
//! receipt printer without needing a real DomJudge instance.
//!
//! # Behavior
//!
//! - `GET  /api/v4/contests/{cid}/balloons?todo=true` returns one balloon
//!   at a time from the scenario queue. Once dripped, that balloon won't
//!   appear in subsequent GETs until it's been re-queued by a restart.
//! - `POST /api/v4/contests/{cid}/balloons/{id}/done` marks the balloon
//!   acknowledged; logs to stdout so the operator can see acks flowing.
//!
//! Run with `cargo run --bin mock-dj -- path/to/scenarios.json`.
//!
//! # Scenarios file format
//!
//! ```json
//! [
//!   {
//!     "problem": "A",
//!     "team": "Müller's Bracket Pushers",
//!     "location": "F12",
//!     "total": {"A": {"color": "red"}},
//!     "balloonid": 1
//!   },
//!   ...
//! ]
//! ```
//!
//! Authentication: the mock accepts any Basic auth header (or none) so
//! the production client's auth code executes unchanged.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Deserialize, Serialize)]
struct TotalValue {
    color: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Balloon {
    problem: String,
    team: String,
    location: Option<String>,
    total: std::collections::HashMap<String, TotalValue>,
    balloonid: usize,
}

#[derive(Clone)]
struct AppState {
    queue: Arc<Mutex<VecDeque<Balloon>>>,
}

#[tokio::main]
async fn main() {
    let scenario_path = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: mock-dj <scenarios.json>");
        std::process::exit(2);
    });

    let raw = std::fs::read_to_string(&scenario_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {}", scenario_path, e));
    let balloons: Vec<Balloon> = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("cannot parse {} as JSON array of balloons: {}", scenario_path, e));

    println!("mock-dj: loaded {} balloons from {}", balloons.len(), scenario_path);

    let state = AppState {
        queue: Arc::new(Mutex::new(VecDeque::from(balloons))),
    };

    let app = Router::new()
        // DomJudge's path is /api/v4/contests/{cid}/balloons; we accept
        // any contest id and ignore it for routing.
        .route("/api/v4/contests/:cid/balloons", get(list_balloons))
        .route("/api/v4/contests/:cid/balloons/:id/done", post(done_balloon))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080")
        .await
        .expect("cannot bind 127.0.0.1:8080");
    println!("mock-dj: listening on http://127.0.0.1:8080/");
    println!("   point config.toml: url = \"http://127.0.0.1:8080/\"");
    axum::serve(listener, app).await.expect("serve failed");
}

/// Drip ONE balloon per request (or empty list if the queue is drained).
/// Real DomJudge returns *all* outstanding balloons in one call; serving
/// them one at a time here makes it easier to watch the printer process
/// each receipt sequentially.
async fn list_balloons(
    State(state): State<AppState>,
    Path(cid): Path<String>,
) -> Json<Vec<Balloon>> {
    let mut q = state.queue.lock().await;
    match q.pop_front() {
        Some(b) => {
            println!("mock-dj: serving balloon id={} team={:?} contest={}", b.balloonid, b.team, cid);
            Json(vec![b])
        }
        None => Json(vec![]),
    }
}

async fn done_balloon(
    State(_state): State<AppState>,
    Path((cid, id)): Path<(String, usize)>,
) -> StatusCode {
    println!("mock-dj: ack balloon id={} contest={}", id, cid);
    StatusCode::OK
}
