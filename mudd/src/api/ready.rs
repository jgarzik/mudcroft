//! Whether this node can serve players: it runs the game, or reaches the
//! node that does. `/ready` tells a load balancer, and the log the
//! administrator.

use std::time::Duration;

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};
use tracing::{info, warn};

use super::{AppState, gateway};
use crate::raft::transport::PeerClient;

/// How long an answer stands: anybody may ask, as often as they like
const GOOD_FOR: Duration = Duration::from_secs(1);

/// How long the primary may take to answer
const ANSWER_LIMIT: Duration = Duration::from_secs(2);

/// How often the log's keeper looks, and after how long without the game it
/// says so (elections take a second or two)
const LOOK_EVERY: Duration = Duration::from_secs(5);
const TELL_AFTER: Duration = Duration::from_secs(20);

/// The latest answer, and when it was found
#[derive(Default)]
pub(super) struct Readiness(Mutex<Option<(Instant, bool)>>);

impl Readiness {
    /// Whether players can play through this node. Who asks meanwhile waits
    /// for the same answer.
    async fn check(&self, state: &AppState) -> bool {
        if state.primary_active() {
            return true;
        }
        let mut latest = self.0.lock().await;
        if let Some((at, ready)) = *latest
            && at.elapsed() < GOOD_FOR
        {
            return ready;
        }
        let ready = reaches_primary(state).await;
        *latest = Some((Instant::now(), ready));
        ready
    }
}

/// Whether the node that this one takes for the primary answers, and is it
/// (a node without a vote never learns that it is gone)
async fn reaches_primary(state: &AppState) -> bool {
    let Some((_, security)) = state.raft_writer.cluster() else {
        return false;
    };
    let Some(addr) = gateway::primary_addr(state) else {
        return false;
    };
    let primary = PeerClient::new(addr, security.clone());
    match timeout(ANSWER_LIMIT, primary.status()).await {
        Ok(Ok(status)) => status.leader == Some(status.node_id),
        _ => false,
    }
}

/// `GET /ready`
pub(super) async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    if state.readiness.check(&state).await {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        let why = json!({ "status": "not ready", "reason": "no server runs the game" });
        (StatusCode::SERVICE_UNAVAILABLE, Json(why))
    }
}

/// Say in the log when no server runs the game for long, and what to do
pub(super) async fn watch(state: AppState) {
    let mut without = None;
    let mut told = false;
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        if state.readiness.check(&state).await {
            if told {
                info!("cluster: the game runs again");
            }
            (without, told) = (None, false);
            continue;
        }
        let since: Instant = *without.get_or_insert_with(Instant::now);
        if !told && since.elapsed() >= TELL_AFTER {
            told = true;
            warn!(
                "cluster: no server runs the game. Start the servers that are down \
                 (`mudd_admin --database <DATABASE> servers` shows them). If they are lost for \
                 good, stop mudd here and run `mudd_admin --database <DATABASE> recover`."
            );
        }
    }
}
