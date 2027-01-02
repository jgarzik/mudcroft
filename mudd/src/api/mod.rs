//! HTTP API module - REST endpoints and WebSocket

mod admin;
mod art;
mod auth;
mod combat;
mod devices;
mod effect_scheduler;
mod equipment;
mod gateway;
mod images;
mod liveness;
mod moderation;
pub mod payments;
mod player_commands;
mod primary;
mod ratelimit;
mod ready;
pub mod scripting;
mod universe;
mod websocket;

use std::sync::Arc;

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use serde::Serialize;
use tokio::sync::RwLock;

use crate::auth::accounts::AccountService;
use crate::credits::CreditManager;
use crate::db::Database;
use crate::images::ImageStore;
use crate::lua::ActionRegistry;
use crate::objects::{ClassRegistry, ObjectStore};
use crate::permissions::PermissionManager;
use crate::player::PlayerManager;
use crate::raft::RaftWriter;
use crate::theme::ThemeRegistry;
use crate::timers::TimerManager;
use crate::venice::VeniceClient;
pub use liveness::PING_EVERY;
pub use ratelimit::RateLimits;
pub use websocket::{ConnectionManager, PlayerSession, ServerMessage};

/// Run `work` to its end even if the caller goes away: a request whose
/// client disconnects is dropped, and must not stop between a saved change
/// and what follows from it
pub(crate) async fn finish<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    match tokio::spawn(work).await {
        Ok(done) => done,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // The server is shutting down, and this caller with it
            Err(_) => std::future::pending().await,
        },
    }
}

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub raft_writer: Arc<RaftWriter>,
    pub connections: Arc<ConnectionManager>,
    pub object_store: Arc<ObjectStore>,
    pub classes: Arc<RwLock<ClassRegistry>>,
    pub actions: Arc<ActionRegistry>,
    pub permissions: Arc<PermissionManager>,
    pub player_manager: Arc<PlayerManager>,
    pub timers: Arc<TimerManager>,
    pub credits: Arc<CreditManager>,
    pub venice: Arc<VeniceClient>,
    pub image_store: Arc<ImageStore>,
    pub(crate) openai_images: Option<Arc<crate::images::OpenAiImages>>,
    pub(crate) auto_room_art: bool,
    pub themes: Arc<ThemeRegistry>,
    /// Login/registration limits: per client IP (twice the configured
    /// rate) and per username (login; the configured rate)
    pub auth_by_ip: Arc<ratelimit::RateLimiter>,
    pub auth_by_user: Arc<ratelimit::RateLimiter>,
    /// Failed logins per username across all clients (ten times the
    /// configured rate): beyond it attempts for the name go one at a time,
    /// a second apart (the owner still gets in, queued)
    pub auth_by_user_global: Arc<ratelimit::RateLimiter>,
    /// The hard cap across all clients (a hundred times the rate): refused
    pub auth_by_user_cap: Arc<ratelimit::RateLimiter>,
    /// Commands per account, in all universes together
    pub commands: Arc<ratelimit::RateLimiter>,
    /// Device tokens (in memory): logins presenting a valid one skip the
    /// slow per-username queue
    pub devices: Arc<devices::DeviceTokens>,
    /// Serializes the slowed attempts per username
    pub auth_user_locks: Arc<ratelimit::KeyedLocks>,
    /// The term this node is the active primary in: leader of a majority,
    /// caches rebuilt (set by api/primary.rs). Game traffic is served
    /// locally only then.
    pub primary: tokio::sync::watch::Receiver<Option<crate::raft::LeaderId>>,
    /// Room images being generated (one job per room)
    pub image_jobs: crate::images::ImageJobs,
    /// Status effects: a cache of the active_effects table
    pub effects: Arc<crate::combat::EffectRegistry>,
    /// Wakes the combat scheduler when a fight or deadline is added
    pub combat_changed: Arc<tokio::sync::Notify>,
    /// Whether this node reaches the game (`/ready`)
    pub(in crate::api) readiness: Arc<ready::Readiness>,
    /// How often connections are asked for a sign of life
    pub(crate) ping_every: std::time::Duration,
}

impl AppState {
    /// Whether this node is the active primary
    pub fn primary_active(&self) -> bool {
        self.primary.borrow().is_some()
    }

    /// Wait up to `limit` for this node to be the active primary (a node
    /// that has just been elected is still rebuilding its caches), or until
    /// it does not lead any more
    pub async fn wait_primary_active(&self, limit: std::time::Duration) -> bool {
        let mut primary = self.primary.clone();
        let raft = self.raft_writer.raft();
        tokio::select! {
            biased;
            active = primary.wait_for(Option::is_some) => active.is_ok(),
            () = crate::raft::membership::lost_lead(raft) => false,
            () = tokio::time::sleep(limit) => false,
        }
    }

    /// The account service, writing through Raft
    pub fn accounts(&self) -> AccountService {
        AccountService::new(self.db.pool().clone(), self.raft_writer.clone())
    }

    /// The bans, writing through Raft
    pub fn bans(&self) -> crate::auth::bans::Bans {
        crate::auth::bans::Bans::new(self.db.pool().clone(), self.raft_writer.clone())
    }
}

/// Build the API router. With `static_dir`, also serve the built web client
/// from it: files by path, and index.html for `/` and any other path no API
/// route claims (client-side routes).
pub async fn router(
    db: Arc<Database>,
    raft_writer: Arc<RaftWriter>,
    static_dir: Option<std::path::PathBuf>,
    limits: RateLimits,
    ping_every: std::time::Duration,
) -> Router {
    let RateLimits {
        auth: auth_limit,
        commands: command_limit,
    } = limits;
    // Before serving: the first unknown-user login must not pay for this
    let _ = tokio::task::spawn_blocking(crate::auth::accounts::prepare_login_timing).await;
    let connections = Arc::new(ConnectionManager::new());
    let object_store = Arc::new(ObjectStore::new(
        db.pool().clone(),
        Some(raft_writer.clone()),
    ));
    let class_registry = ClassRegistry::with_db(db.pool().clone(), raft_writer.clone());
    let actions = Arc::new(ActionRegistry::with_db(
        db.pool().clone(),
        raft_writer.clone(),
    ));
    let permissions = Arc::new(PermissionManager::with_db(
        db.pool().clone(),
        Some(raft_writer.clone()),
    ));
    let player_manager = Arc::new(PlayerManager::new(object_store.clone()));
    let timers = Arc::new(TimerManager::new(
        Some(db.pool().clone()),
        Some(raft_writer.clone()),
    ));
    let credits = Arc::new(CreditManager::new(
        Some(db.pool().clone()),
        Some(raft_writer.clone()),
    ));
    let venice = Arc::new(VeniceClient::new());
    let image_store = Arc::new(ImageStore::new(db.pool().clone(), raft_writer.clone()));
    let themes = Arc::new(ThemeRegistry::new());

    // The caches are built from the tables when this node becomes primary
    // (api/primary.rs)
    let effects = crate::combat::EffectRegistry::shared();

    let classes = Arc::new(RwLock::new(class_registry));

    let (primary_tx, primary_rx) = tokio::sync::watch::channel(None);
    let state = AppState {
        db,
        raft_writer,
        connections,
        object_store,
        classes,
        actions,
        permissions,
        player_manager,
        timers,
        credits,
        venice,
        image_store,
        openai_images: crate::images::OpenAiImages::from_env().map(Arc::new),
        auto_room_art: !std::env::var("MUDD_AUTO_ROOM_ART")
            .is_ok_and(|value| matches!(value.as_str(), "0" | "false")),
        themes,
        image_jobs: crate::images::ImageJobs::new(),
        primary: primary_rx,
        auth_by_ip: Arc::new(ratelimit::RateLimiter::new(auth_limit.saturating_mul(2))),
        auth_by_user: Arc::new(ratelimit::RateLimiter::new(auth_limit)),
        auth_by_user_global: Arc::new(ratelimit::RateLimiter::new(auth_limit.saturating_mul(10))),
        auth_by_user_cap: Arc::new(ratelimit::RateLimiter::new(auth_limit.saturating_mul(100))),
        commands: Arc::new(ratelimit::RateLimiter::new(command_limit)),
        auth_user_locks: Arc::new(ratelimit::KeyedLocks::default()),
        devices: Arc::new(devices::DeviceTokens::default()),
        effects,
        combat_changed: Arc::new(tokio::sync::Notify::new()),
        readiness: Default::default(),
        ping_every,
    };

    // Timers, heartbeats and status effects run on the primary only. A node
    // that is already the leader (always, for a single node) waits for its
    // caches before serving, so no request races their first load.
    let leader_at_start = state.raft_writer.is_leader();
    tokio::spawn(primary::run(state.clone(), primary_tx));
    if state.raft_writer.cluster().is_some() {
        tokio::spawn(ready::watch(state.clone()));
    }
    if leader_at_start
        && !state
            .wait_primary_active(std::time::Duration::from_secs(30))
            .await
    {
        tracing::warn!("not the active primary yet; serving as a gateway until then");
    }

    let api = Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(ready::ready))
        .route("/ws", get(websocket::ws_handler))
        .nest("/images", images::router())
        // On a gateway these are forwarded to the primary
        .merge(
            auth::router()
                .merge(universe::router())
                .merge(moderation::router())
                .merge(admin::router(&state))
                .route_layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    gateway::forward_to_primary,
                ))
                // Outermost: before a gateway forwards anything
                .route_layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    ratelimit::limit_auth_by_ip,
                )),
        );

    let app = match static_dir {
        Some(dir) => {
            let index = tower_http::services::ServeFile::new(dir.join("index.html"));
            let files = tower_http::services::ServeDir::new(dir).fallback(index);
            api.fallback_service(files).with_state(state.clone())
        }
        None => api.route("/", get(root)).with_state(state.clone()),
    };
    let app = with_web_layers(app);
    gateway::install_hooks(&state, &app);
    app
}

/// What a front-end proxy would otherwise add: gzip for text (images and
/// WebSocket upgrades pass through) and browser security headers
fn with_web_layers(app: Router) -> Router {
    use axum::http::{HeaderValue, header};
    use tower_http::set_header::SetResponseHeaderLayer;
    app.layer(tower_http::compression::CompressionLayer::new())
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
}

/// Root endpoint
async fn root() -> impl IntoResponse {
    Json(RootResponse {
        name: "mudd",
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Serialize)]
struct RootResponse {
    name: &'static str,
    version: &'static str,
}

/// Health check endpoint
async fn health_check(State(state): State<AppState>) -> impl IntoResponse {
    match state.db.health_check().await {
        Ok(()) => (
            StatusCode::OK,
            Json(HealthResponse {
                status: "healthy",
                database: "ok",
            }),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(HealthResponse {
                status: "unhealthy",
                database: "error",
            }),
        ),
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    database: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dropping the caller (its client went away) does not stop the work
    #[tokio::test]
    async fn test_finish_outlives_its_caller() {
        let (go, gate) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let mut caller = Box::pin(finish(async move {
            let _ = gate.await;
            let _ = done.send(());
        }));
        assert!(futures_util::poll!(&mut caller).is_pending());
        drop(caller);
        go.send(()).expect("the work still waits");
        finished.await.expect("the work went on to its end");
    }
}
