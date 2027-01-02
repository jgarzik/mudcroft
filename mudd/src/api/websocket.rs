//! WebSocket handler for real-time player connections

use std::collections::BTreeMap;

use axum::{
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, mpsc, watch};
use tracing::{info, warn};

use super::AppState;
use super::liveness::Liveness;
use super::player_commands::Vitals;
use super::scripting::{self, ScriptContext};
use crate::auth::accounts::Account;
use crate::auth::bans::BanScope;
use crate::images::ArtKind;
use crate::permissions::AccessLevel;
use crate::universe::validate_universe_id;

/// A connected player session
#[derive(Debug)]
pub struct PlayerSession {
    pub player_id: String,
    pub account_id: String,
    pub universe_id: String,
    pub room_id: Option<String>,
    pub sender: mpsc::Sender<ServerMessage>,
    /// Set to the reason when the session is to end. Apart from the message
    /// queue, so a client that stopped reading cannot hold it up.
    pub kick: watch::Sender<Option<String>>,
    /// Unique per WebSocket connection, so a replaced connection's cleanup
    /// never removes its replacement
    pub conn_id: u64,
}

/// Sessions are keyed by (universe, player): player ids are per universe,
/// and one account may play several universes at once
type SessionKey = (String, String);

fn key(universe_id: &str, player_id: &str) -> SessionKey {
    (universe_id.to_string(), player_id.to_string())
}

/// Grace period for reconnection (prevents inventory drop on brief disconnects)
pub(crate) const RECONNECT_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);

/// The same for players whose server was lost. Not their doing, and it takes
/// longer: a server starts, or they find another, and their clients wait up
/// to 10 s between tries.
pub(crate) const LOST_SERVER_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(30);

/// Connection manager for all active WebSocket connections
#[derive(Default)]
pub struct ConnectionManager {
    sessions: RwLock<BTreeMap<SessionKey, PlayerSession>>,
    /// Pending disconnect tasks that can be cancelled on reconnect
    /// Scheduled disconnects: (generation, cancel signal)
    pending_disconnects: RwLock<BTreeMap<SessionKey, (u64, tokio::sync::oneshot::Sender<()>)>>,
    next_conn_id: std::sync::atomic::AtomicU64,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh connection id
    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Cancel any pending disconnect for this player (called on reconnect)
    pub async fn cancel_pending_disconnect(&self, universe_id: &str, player_id: &str) -> bool {
        let pending = self
            .pending_disconnects
            .write()
            .await
            .remove(&key(universe_id, player_id));
        if let Some((_, cancel_tx)) = pending {
            // Send cancel signal - ignore result since receiver may be dropped
            let _ = cancel_tx.send(());
            info!("Cancelled pending disconnect for player {}", player_id);
            true
        } else {
            false
        }
    }

    /// Schedule a delayed disconnect (grace period for reconnection).
    /// Returns the cancel signal and the disconnect's generation, for
    /// `claim_expired_disconnect`.
    pub async fn schedule_disconnect(
        &self,
        universe_id: &str,
        player_id: &str,
    ) -> (tokio::sync::oneshot::Receiver<()>, u64) {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let disconnect_id = self.next_conn_id();
        self.pending_disconnects
            .write()
            .await
            .insert(key(universe_id, player_id), (disconnect_id, cancel_tx));
        (cancel_rx, disconnect_id)
    }

    /// Start handling the disconnect of a player whose server was lost
    /// (recorded online, not connected here): records a pending disconnect
    /// (a reconnect cancels it, as during a grace period) and returns its
    /// disconnect id, for claim_expired_disconnect right before acting. None
    /// if they have a live session or a disconnect already pending here,
    /// which then stays in charge.
    pub async fn begin_orphaned_disconnect(
        &self,
        universe_id: &str,
        player_id: &str,
    ) -> Option<u64> {
        let k = key(universe_id, player_id);
        let sessions = self.sessions.read().await;
        let mut pending = self.pending_disconnects.write().await;
        if sessions.contains_key(&k) || pending.contains_key(&k) {
            return None;
        }
        let disconnect_id = self.next_conn_id();
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        pending.insert(k, (disconnect_id, cancel_tx));
        Some(disconnect_id)
    }

    /// When a grace period expires: claim the disconnect for handling. True
    /// only if it is still the pending one (`disconnect_id`) and the player
    /// has no session, checked under the sessions lock so a reconnect that
    /// raced past the cancel is never treated as gone.
    pub async fn claim_expired_disconnect(
        &self,
        universe_id: &str,
        player_id: &str,
        disconnect_id: u64,
    ) -> bool {
        let k = key(universe_id, player_id);
        let sessions = self.sessions.read().await;
        let mut pending = self.pending_disconnects.write().await;
        if !pending.get(&k).is_some_and(|(g, _)| *g == disconnect_id) {
            return false;
        }
        pending.remove(&k);
        !sessions.contains_key(&k)
    }

    /// Register a player session. A previous connection for the same
    /// (universe, player) is replaced: it is sent `Replaced`, then its sender
    /// is dropped, which ends that connection's loop after delivering it.
    /// False if the player has a newer connection already: that one stays.
    pub async fn register(&self, session: PlayerSession) -> bool {
        let k = key(&session.universe_id, &session.player_id);
        let mut sessions = self.sessions.write().await;
        if sessions
            .get(&k)
            .is_some_and(|s| s.conn_id > session.conn_id)
        {
            return false;
        }
        if let Some(old) = sessions.insert(k, session) {
            let _ = old.sender.try_send(ServerMessage::Replaced {
                message: "You connected from another window; this one is now disconnected."
                    .to_string(),
            });
        }
        true
    }

    /// End every session (this node stopped being the primary): dropping
    /// their senders ends their loops. Players reconnect, through this node
    /// as a gateway or to the new primary.
    pub async fn close_all(&self) {
        self.sessions.write().await.clear();
    }

    /// Remove a player session, but only if it is still `conn_id`'s.
    /// Returns false if a newer connection had replaced it.
    pub async fn unregister(&self, universe_id: &str, player_id: &str, conn_id: u64) -> bool {
        let mut sessions = self.sessions.write().await;
        let k = key(universe_id, player_id);
        if sessions.get(&k).is_some_and(|s| s.conn_id == conn_id) {
            sessions.remove(&k);
            return true;
        }
        false
    }

    /// End an account's sessions, in one universe or all of them, telling
    /// the player why; false if there were none. The clients do not
    /// reconnect by themselves.
    pub async fn kick(&self, scope: &BanScope, account_id: &str, message: &str) -> bool {
        let mut kicked = false;
        for session in self.sessions.read().await.values() {
            let inside = match scope {
                BanScope::Server => true,
                BanScope::Universe(id) => session.universe_id == *id,
            };
            if inside && session.account_id == account_id {
                session.kick.send_replace(Some(message.to_string()));
                kicked = true;
            }
        }
        kicked
    }

    /// End every session in a universe, telling the players why
    pub async fn kick_everyone(&self, universe_id: &str, message: &str) {
        let sessions = self.sessions.read().await;
        for session in sessions.values().filter(|s| s.universe_id == universe_id) {
            session.kick.send_replace(Some(message.to_string()));
        }
    }

    /// The accounts playing in the universe
    pub async fn accounts(&self, universe_id: &str) -> Vec<String> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.universe_id == universe_id)
            .map(|s| s.account_id.clone())
            .collect()
    }

    /// Get a player's sender channel
    pub async fn get_sender(
        &self,
        universe_id: &str,
        player_id: &str,
    ) -> Option<mpsc::Sender<ServerMessage>> {
        self.sessions
            .read()
            .await
            .get(&key(universe_id, player_id))
            .map(|s| s.sender.clone())
    }

    /// Send a message to a specific player.
    ///
    /// Never blocks: if the player's queue is full (a client that stopped
    /// reading) the message is dropped, so one slow client cannot stall
    /// other players or the player's own command handler.
    pub async fn send_to_player(&self, universe_id: &str, player_id: &str, msg: ServerMessage) {
        if let Some(sender) = self.get_sender(universe_id, player_id).await {
            try_deliver(player_id, &sender, msg);
        }
    }

    /// Broadcast a message to all players in a room
    pub async fn broadcast_room(&self, universe_id: &str, room_id: &str, msg: ServerMessage) {
        self.broadcast_room_except(universe_id, room_id, &[], msg)
            .await;
    }

    /// Broadcast to all players in a room but those in `except`
    pub async fn broadcast_room_except(
        &self,
        universe_id: &str,
        room_id: &str,
        except: &[&str],
        msg: ServerMessage,
    ) {
        // Copy the recipients out so the lock is not held while sending
        let recipients: Vec<(String, mpsc::Sender<ServerMessage>)> = self
            .sessions
            .read()
            .await
            .values()
            .filter(|s| {
                s.universe_id == universe_id
                    && s.room_id.as_deref() == Some(room_id)
                    && !except.contains(&s.player_id.as_str())
            })
            .map(|s| (s.player_id.clone(), s.sender.clone()))
            .collect();
        for (player_id, sender) in recipients {
            try_deliver(&player_id, &sender, msg.clone());
        }
    }

    /// Every connected player in the universe
    pub async fn player_ids(&self, universe_id: &str) -> Vec<String> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.universe_id == universe_id)
            .map(|s| s.player_id.clone())
            .collect()
    }

    /// (player_id, room_id) for every connected player in the universe
    /// that is in a room
    pub async fn player_rooms(&self, universe_id: &str) -> Vec<(String, String)> {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| s.universe_id == universe_id)
            .filter_map(|s| s.room_id.clone().map(|r| (s.player_id.clone(), r)))
            .collect()
    }

    /// Update player's room
    pub async fn update_room(&self, universe_id: &str, player_id: &str, room_id: Option<String>) {
        if let Some(session) = self
            .sessions
            .write()
            .await
            .get_mut(&key(universe_id, player_id))
        {
            session.room_id = room_id;
        }
    }

    /// Get player's current room ID
    pub async fn get_room_id(&self, universe_id: &str, player_id: &str) -> Option<String> {
        self.sessions
            .read()
            .await
            .get(&key(universe_id, player_id))
            .and_then(|s| s.room_id.clone())
    }

    /// The account of a connected player, or None if not connected
    pub async fn account_id(&self, universe_id: &str, player_id: &str) -> Option<String> {
        self.sessions
            .read()
            .await
            .get(&key(universe_id, player_id))
            .map(|s| s.account_id.clone())
    }
}

/// Queue a message for one client without waiting; drop it if the client's
/// queue is full or closed
fn try_deliver(player_id: &str, sender: &mpsc::Sender<ServerMessage>, msg: ServerMessage) {
    match sender.try_send(msg) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!("Dropping message for player {}: queue full", player_id)
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            warn!(
                "Failed to send message to player {}: disconnected",
                player_id
            )
        }
    }
}

/// Per-connection outgoing queue size. Generous so a burst of script output
/// fits; a client that stops reading only loses its own messages.
const CLIENT_QUEUE_SIZE: usize = 256;

/// Messages sent from server to client
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum ServerMessage {
    /// Welcome message on connect
    #[serde(rename = "welcome")]
    Welcome {
        player_id: String,
        theme_id: String,
        room_art: bool,
        sprite_art: bool,
    },
    /// Text output to display
    #[serde(rename = "output")]
    Output { text: String },
    /// Ask the player to confirm a payment; answered with a `confirm`
    /// client message (or by typing yes / no)
    #[serde(rename = "confirm")]
    Confirm {
        id: String,
        text: String,
        amount: i64,
    },
    /// Room description
    #[serde(rename = "room")]
    Room {
        #[serde(flatten)]
        scene: RoomScene,
    },
    /// The player's own numbers, sent to subscribed sessions when they
    /// change
    #[serde(rename = "status")]
    Status {
        #[serde(flatten)]
        vitals: Vitals,
    },
    /// An unsolicited update to the room illustration and its contents.
    #[serde(rename = "room_scene")]
    RoomScene { scene: Option<RoomScene> },
    /// Error message
    #[serde(rename = "error")]
    Error { message: String },
    /// Command echo (for confirmation)
    #[serde(rename = "echo")]
    Echo { command: String },
    /// This connection was replaced by a newer one for the same player and
    /// is about to close; clients must not reconnect automatically
    #[serde(rename = "replaced")]
    Replaced { message: String },
    /// The server ended the session and says why (a kick, a ban, a new
    /// password); the connection is about to close and clients must not
    /// reconnect automatically
    #[serde(rename = "kicked")]
    Kicked { message: String },
    /// A command sent with an id has been saved (or had been already)
    #[serde(rename = "done")]
    Done { id: String },
    /// No reply: the command already said everything it had to (e.g. a verb
    /// handler that only used game.send). Never sent to clients.
    #[serde(skip)]
    Silent,
    /// End this session now (the player quit): the session loop stops and
    /// handles the disconnect at once. Never sent to clients.
    #[serde(skip)]
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoomScene {
    id: String,
    name: String,
    description: String,
    exits: Vec<String>,
    contents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_hash: Option<String>,
    entities: Vec<SceneEntity>,
    image_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SceneEntity {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    kind: SceneKind,
    image_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SceneKind {
    Player,
    Creature,
    Object,
}

/// Messages sent from client to server
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ClientMessage {
    /// Player command input
    #[serde(rename = "command")]
    Command {
        text: String,
        /// Optional, up to 64 characters: answered with `done` once saved,
        /// and never run twice (a gateway sets it to retry after failover)
        #[serde(default)]
        id: Option<String>,
    },
    /// Ping to keep connection alive
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "subscribe_scene")]
    SubscribeScene,
    /// Answer to a payment prompt
    #[serde(rename = "confirm")]
    Confirm { id: String, accept: bool },
}

/// WebSocket query parameters
#[derive(Debug, Deserialize)]
pub struct WsParams {
    pub token: Option<String>,
    pub universe: Option<String>,
}

/// Check a connection's universe and token: the account and the normalized
/// universe id, or the HTTP status and reason to refuse it with
async fn admit(
    state: &AppState,
    universe: Option<&str>,
    token: Option<&str>,
) -> Result<Admission, (axum::http::StatusCode, String)> {
    use axum::http::StatusCode;
    let universe_id = match universe {
        Some(id) => validate_universe_id(id).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid universe ID: {}", e),
            )
        })?,
        None => {
            return Err((
                StatusCode::BAD_REQUEST,
                "Universe ID required in query param: ?universe=<id>".to_string(),
            ));
        }
    };
    match state.object_store.universe_exists(&universe_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err((
                StatusCode::NOT_FOUND,
                format!("Universe not found: {}", universe_id),
            ));
        }
        Err(e) => {
            warn!("Error checking universe: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to verify universe".to_string(),
            ));
        }
    }
    let conn_id = state.connections.next_conn_id();
    // A valid token is required: there are no guests
    let account = match token {
        Some(token) => state.accounts().validate_token(token).await.ok().flatten(),
        None => None,
    };
    let Some(account) = account else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "A valid token is required: ?token=<token>".to_string(),
        ));
    };
    Ok(Admission {
        conn_id,
        account,
        universe_id,
        token: token.unwrap_or_default().to_string(),
    })
}

/// A player let in: who, where, and the token that proved it
struct Admission {
    /// Taken before the token was checked, so connections are in the order
    /// of their logins: one made with an ended login cannot replace one
    /// made with the login after it
    conn_id: u64,
    account: Account,
    universe_id: String,
    token: String,
}

impl Admission {
    /// Whether the token is still the account's. Checked again once the
    /// session is registered: a password change, a ban or the universe's
    /// deletion commits first and
    /// then ends the registered sessions, so a player connecting meanwhile
    /// is caught by one or the other.
    async fn still_holds(&self, state: &AppState) -> bool {
        let holder = state.accounts().validate_token(&self.token).await;
        matches!(holder, Ok(Some(account)) if account.id == self.account.id)
            && self.ban(state).await.is_none()
            && matches!(
                state.object_store.universe_exists(&self.universe_id).await,
                Ok(true)
            )
    }

    /// What to tell the player if they are banned from this universe
    async fn ban(&self, state: &AppState) -> Option<String> {
        let scope = BanScope::Universe(self.universe_id.clone());
        match state.bans().reason(&scope, &self.account.id).await {
            Ok(reason) => reason.map(|r| super::moderation::ban_message(&scope, &r)),
            Err(e) => {
                warn!("reading the bans of {} failed: {}", self.universe_id, e);
                Some("The world is unavailable. Try again later.".to_string())
            }
        }
    }
}

/// Handle WebSocket upgrade with optional token authentication
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(params): Query<WsParams>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let ws = ws
        .max_message_size(MAX_CLIENT_MESSAGE)
        .max_frame_size(MAX_CLIENT_MESSAGE);
    // A node that is not the primary is a gateway: the session runs on the
    // primary, and this node relays it (and follows a failover)
    if state.raft_writer.cluster().is_some() && !state.primary_active() {
        // Just elected: give the node a moment to rebuild its caches
        let activating = state.raft_writer.is_leader()
            && state
                .wait_primary_active(std::time::Duration::from_secs(5))
                .await;
        if !activating {
            if state.raft_writer.is_leader() {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "The primary is starting; try again",
                )
                    .into_response();
            }
            return super::gateway::ws_upgrade(ws, params, state).await;
        }
    }
    match admit(&state, params.universe.as_deref(), params.token.as_deref()).await {
        Ok(admission) => ws
            .on_upgrade(move |socket| {
                handle_socket(SessionIo::Local(Box::new(socket)), state, admission)
            })
            .into_response(),
        Err((status, reason)) => (status, reason).into_response(),
    }
}

/// A game session forwarded by a gateway (runs on the primary): the same
/// checks as a direct connection, then the same session
pub async fn serve_remote_session(
    state: AppState,
    open: crate::raft::transport::GameOpen,
    mut stream: crate::raft::transport::GameStream,
) {
    if !state
        .wait_primary_active(std::time::Duration::from_secs(5))
        .await
    {
        // Not (yet) the primary: the gateway retries quietly
        stream.end(crate::raft::transport::NOT_PRIMARY).await;
        return;
    }
    match admit(&state, Some(&open.universe), Some(&open.token)).await {
        Ok(admission) => handle_socket(SessionIo::Remote(stream), state, admission).await,
        Err((_, reason)) => {
            let msg = ServerMessage::Error { message: reason };
            if let Ok(json) = serde_json::to_string(&msg) {
                stream.send(&json).await;
            }
            stream.end("refused").await;
        }
    }
}

/// What comes from a player's connection
enum Received {
    Text(String),
    /// A sign of life, no more
    Other,
    /// The player left, or their own connection broke
    Left,
    /// The server they were connected to is gone
    GatewayLost,
}

/// A player's connection: a local WebSocket, or a session a gateway relays
/// over the cluster port
pub enum SessionIo {
    Local(Box<WebSocket>),
    Remote(crate::raft::transport::GameStream),
}

impl SessionIo {
    /// Send a message's JSON; false when the connection is gone, which a
    /// client that stopped reading counts as: waiting for it would keep its
    /// session in the world, out of reach of a kick
    async fn send(&mut self, text: String) -> bool {
        let sent = async {
            match self {
                SessionIo::Local(ws) => ws.send(Message::Text(text.into())).await.is_ok(),
                SessionIo::Remote(stream) => stream.send(&text).await,
            }
        };
        tokio::time::timeout(SEND_TIMEOUT, sent)
            .await
            .unwrap_or(false)
    }

    /// What comes next from the player. Cancel-safe.
    async fn recv(&mut self) -> Received {
        use crate::raft::transport::GameFrame;
        match self {
            SessionIo::Local(ws) => match ws.recv().await {
                Some(Ok(Message::Text(text))) => Received::Text(text.to_string()),
                Some(Ok(Message::Close(_))) | None => Received::Left,
                _ => Received::Other,
            },
            SessionIo::Remote(stream) => match stream.recv().await {
                Some(GameFrame::Text(text)) => Received::Text(text),
                Some(GameFrame::End(_)) => Received::Left,
                None => Received::GatewayLost,
            },
        }
    }

    /// Ask for a sign of life; false when the connection is gone. A browser
    /// answers by itself; a gateway sends pings of its own.
    async fn ping(&mut self) -> bool {
        let SessionIo::Local(ws) = self else {
            return true;
        };
        let sent = ws.send(Message::Ping(Default::default()));
        matches!(tokio::time::timeout(SEND_TIMEOUT, sent).await, Ok(Ok(())))
    }

    /// The session ends on purpose (a gateway must not take it for a
    /// failover)
    async fn finish(&mut self) {
        if let SessionIo::Remote(stream) = self {
            let _ = tokio::time::timeout(GOODBYE_TIMEOUT, stream.end("session ended")).await;
        }
    }
}

/// Welcome a player whose session is open, and bring them to the spawn
/// room. Returns the room as they were shown it.
async fn enter_world(
    state: &AppState,
    socket: &mut SessionIo,
    universe_id: &str,
    account_id: &str,
    access_level: AccessLevel,
    spawn_room_id: Option<String>,
) -> Option<RoomScene> {
    let player_id = crate::player::PlayerManager::player_path(account_id);
    // Send welcome message with theme
    // TODO: Get theme_id from universe config
    let theme_id = crate::theme::DEFAULT_THEME_ID.to_string();
    let welcome = ServerMessage::Welcome {
        player_id: player_id.clone(),
        theme_id,
        room_art: access_level >= AccessLevel::Builder
            && super::art::configured(state, ArtKind::Background),
        sprite_art: access_level >= AccessLevel::Builder
            && super::art::configured(state, ArtKind::Sprite),
    };
    if let Ok(json) = serde_json::to_string(&welcome) {
        let _ = socket.send(json).await;
    }

    // Move player to spawn room and send room description
    let mut entered = None;
    if let Some(room_id) = spawn_room_id {
        // Sync player's location to DB
        if let Err(e) = state
            .player_manager
            .move_player(universe_id, &player_id, &room_id)
            .await
        {
            warn!("Failed to sync player location to DB: {}", e);
        }

        // Send initial room description
        if let Some(room_msg @ ServerMessage::Room { .. }) =
            build_room_message(state, universe_id, &room_id, Some(account_id)).await
            && let Ok(json) = serde_json::to_string(&room_msg)
        {
            if let ServerMessage::Room { scene } = room_msg {
                entered = Some(scene);
            }
            let _ = socket.send(json).await;
        }

        // Arriving in the world counts as entering the spawn room
        run_hook(
            state,
            universe_id,
            Hook::new(
                &room_id,
                Some(&room_id),
                "on_enter",
                &player_id,
                serde_json::json!({ "from": null }),
            ),
        )
        .await;
    } else {
        // No spawn location - player stays nowhere
        let msg = ServerMessage::Output {
            text: "Universe not initialized. Wizards: use 'setportal' command.".to_string(),
        };
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = socket.send(json).await;
        }
    }
    entered
}

/// Handle an individual WebSocket connection
async fn handle_socket(mut socket: SessionIo, state: AppState, admission: Admission) {
    // Told over the connection: a browser cannot read a refused upgrade
    if let Some(message) = admission.ban(&state).await {
        send_goodbye(&mut socket, message).await;
        socket.finish().await;
        return;
    }
    let account = admission.account.clone();
    let universe_id = admission.universe_id.clone();
    // Create message channel for this connection
    let (tx, mut rx) = mpsc::channel::<ServerMessage>(CLIENT_QUEUE_SIZE);
    let (kick, mut kicked) = watch::channel(None);
    let own_kick = kick.clone();
    let mut world_changes = state.raft_writer.world_changes();
    let mut art_changes = state.image_jobs.changes();
    let mut last_scene: Option<RoomScene> = None;
    let mut last_vitals = None;
    let mut scene_updates = false;

    let access_level = state
        .permissions
        .get_access_level(&universe_id, &account.id)
        .await;
    let account_id = account.id.clone();

    // The account's persistent player object in this universe
    let player_id = crate::player::PlayerManager::player_path(&account_id);
    let player_id_clone = player_id.clone();

    // Cancel any pending disconnect for this player (reconnection within grace period)
    let was_reconnect = state
        .connections
        .cancel_pending_disconnect(&universe_id, &player_id)
        .await;
    if was_reconnect {
        info!("Player {} reconnected within grace period", player_id);
    }

    // Ensure the player object exists and find where it spawns
    let spawn_room_id = {
        let name = account.username.as_str();
        match state
            .player_manager
            .get_or_create_player(&account_id, &universe_id, name)
            .await
        {
            Ok(player) => {
                info!(
                    "WebSocket connected: {} ({}) universe={} access={:?}",
                    player_id, name, universe_id, access_level
                );
                // Get spawn location from player manager
                state
                    .player_manager
                    .get_spawn_location(&player, &universe_id)
                    .await
                    .ok()
                    .flatten()
            }
            Err(e) => {
                warn!("Failed to create player object: {}", e);
                None
            }
        }
    };

    // Create session (replacing any older connection for this player)
    let conn_id = admission.conn_id;
    let session = PlayerSession {
        player_id: player_id.clone(),
        account_id: account_id.clone(),
        universe_id: universe_id.clone(),
        room_id: spawn_room_id.clone(),
        sender: tx,
        kick,
        conn_id,
    };

    if !state.connections.register(session).await {
        send_goodbye(&mut socket, "You connected again meanwhile.".to_string()).await;
        socket.finish().await;
        return;
    }
    let holds = admission.still_holds(&state).await;
    if !holds {
        // Through the loop below, so the disconnect is handled as usual
        own_kick.send_replace(Some("Your login has ended. Log in again.".to_string()));
    }
    // Recorded, so the next primary can handle this player's disconnect if
    // the server this session is on dies
    let online_since = match state
        .player_manager
        .mark_online(&universe_id, &player_id)
        .await
    {
        Ok(since) => since,
        Err(e) => {
            warn!("recording {} as online failed: {}", player_id, e);
            String::new()
        }
    };

    if holds {
        last_scene = enter_world(
            &state,
            &mut socket,
            &universe_id,
            &account_id,
            access_level,
            spawn_room_id,
        )
        .await;
    }

    // Main loop: handle incoming messages and outgoing messages
    // Set when the player quit (no grace period)
    let mut quit = false;
    let mut gateway_lost = false;
    let mut liveness = Liveness::new(state.ping_every);
    // A gateway of an older version does not ping: silence tells nothing
    let mut pings = matches!(socket, SessionIo::Local(_));
    loop {
        // Checked before every message: nothing runs once kicked
        let reason: Option<String> = kicked.borrow_and_update().clone();
        if let Some(message) = reason {
            send_goodbye(&mut socket, message).await;
            break;
        }
        tokio::select! {
            Ok(()) = kicked.changed() => {}
            // Handle outgoing messages from our channel. The channel closes
            // when a newer connection for this player replaces us.
            msg = rx.recv() => {
                let Some(mut msg) = msg else { break };
                if matches!(msg, ServerMessage::Quit) {
                    quit = true;
                    break;
                }
                if let ServerMessage::Room { scene } = &mut msg {
                    if scene_updates
                        && let Ok(current) = current_scene(&state, &universe_id, &player_id).await {
                        let Some(current) = current else { continue; };
                        *scene = current;
                    }
                    last_scene = Some(scene.clone());
                }
                if let Ok(json) = serde_json::to_string(&msg)
                    && !socket.send(json).await {
                        break;
                    }
            }
            update = async {
                tokio::select! {
                    update = world_changes.changed() => update,
                    update = art_changes.changed() => update,
                }
            }, if scene_updates => {
                if update.is_err() { break; }
                if let Ok(scene) = current_scene(&state, &universe_id, &player_id).await
                    && scene != last_scene {
                    let update = ServerMessage::RoomScene { scene: scene.clone() };
                    if let Ok(json) = serde_json::to_string(&update)
                        && !socket.send(json).await {
                            break;
                        }
                    last_scene = scene;
                }
                if !send_new_vitals(&state, &universe_id, &account_id, &player_id, &mut last_vitals, &mut socket).await {
                    break;
                }
            }
            // Handle incoming messages from WebSocket
            result = socket.recv() => {
                liveness.heard();
                match result {
                    Received::Text(text) => {
                        if let Ok(client_msg) = serde_json::from_str::<ClientMessage>(&text) {
                            pings |= matches!(client_msg, ClientMessage::Ping);
                            if matches!(client_msg, ClientMessage::SubscribeScene) {
                                scene_updates = true;
                                // A client may subscribe again: answer anew
                                last_vitals = None;
                                if within_limit(&state, &account_id).is_err() {
                                    continue;
                                }
                                if !send_new_vitals(&state, &universe_id, &account_id, &player_id, &mut last_vitals, &mut socket).await {
                                    break;
                                }
                                continue;
                            }
                            // Read the level per command: a promotion or
                            // demotion applies to this open session at once
                            let access_level = state.permissions.get_access_level(&universe_id, &account_id).await;
                            handle_client_message(&state, &universe_id, &player_id, &account_id, access_level, client_msg).await;
                        }
                    }
                    Received::Other => {}
                    Received::Left => break,
                    Received::GatewayLost => {
                        gateway_lost = true;
                        break;
                    }
                }
            }
            due = liveness.ping_due(), if pings => {
                if !due {
                    info!("{} has been silent for too long", player_id);
                    gateway_lost = matches!(socket, SessionIo::Remote(_));
                    break;
                }
                if !socket.ping().await {
                    break;
                }
            }
        }
    }
    // Ended here on purpose, unless this node stepped down: then a gateway
    // relaying the session must take it for a failover and move it on
    if state.primary_active() {
        socket.finish().await;
    }

    // Unregister session immediately (stops message delivery). A connection
    // that was replaced by a newer one leaves the new session alone, and
    // the player is still connected: no disconnect handling.
    let replaced = !state
        .connections
        .unregister(&universe_id, &player_id_clone, conn_id)
        .await;
    info!("WebSocket disconnected: {}", player_id_clone);

    // Grace period before handling disconnect, so a reconnect does not drop
    // inventory
    // Quit: the disconnect is handled now, without the grace period
    if quit && !replaced {
        let room = state
            .object_store
            .get(&universe_id, &player_id_clone)
            .await
            .ok()
            .flatten()
            .and_then(|p| p.parent_id);
        if let Err(e) = state
            .player_manager
            .finish_disconnect(&universe_id, &player_id_clone, &online_since)
            .await
        {
            warn!("Error handling player quit: {}", e);
        }
        disconnect_hook(&state, &universe_id, &player_id_clone, room).await;
        return;
    }
    if !replaced {
        let (cancel_rx, disconnect_id) = state
            .connections
            .schedule_disconnect(&universe_id, &player_id_clone)
            .await;

        // Clone what we need for the spawned task
        let state_clone = state.clone();
        let player_id_for_task = player_id_clone.clone();
        let universe_for_task = universe_id.clone();
        let since_for_task = online_since.clone();
        let grace = match gateway_lost {
            true => LOST_SERVER_GRACE_PERIOD,
            false => RECONNECT_GRACE_PERIOD,
        };

        tokio::spawn(async move {
            // Wait for grace period or cancellation
            tokio::select! {
                _ = tokio::time::sleep(grace) => {
                    // Grace period expired: handle the disconnect, unless
                    // the player is connected again
                    if !state_clone.connections.claim_expired_disconnect(&universe_for_task, &player_id_for_task, disconnect_id).await {
                        info!("Disconnect handling skipped for {} (connected again)", player_id_for_task);
                        return;
                    }
                    let room = state_clone.object_store.get(&universe_for_task, &player_id_for_task).await.ok().flatten().and_then(|p| p.parent_id);
                    if let Err(e) = state_clone.player_manager.finish_disconnect(&universe_for_task, &player_id_for_task, &since_for_task).await {
                        warn!("Error handling player disconnect: {}", e);
                    }
                    disconnect_hook(&state_clone, &universe_for_task, &player_id_for_task, room).await;
                    info!("Disconnect handling completed for {} (grace period expired)", player_id_for_task);
                }
                _ = cancel_rx => {
                    // Reconnection cancelled the disconnect - do nothing
                    info!("Disconnect handling cancelled for {} (reconnected)", player_id_for_task);
                }
            }
        });
    }
}

/// The room a player was in gets on_disconnect when their grace period
/// ends (an engine hook, as the room's owner)
pub(crate) async fn disconnect_hook(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    room: Option<String>,
) {
    let Some(room) = room else { return };
    let has_code = state
        .object_store
        .get(universe_id, &room)
        .await
        .ok()
        .flatten()
        .is_some_and(|r| r.code_hash.is_some());
    if has_code {
        super::combat::engine_hook(
            state,
            universe_id,
            &room,
            Some(room.clone()),
            "on_disconnect",
            serde_json::json!({ "player_id": player_id }),
        )
        .await;
    }
}

/// Handle a message from the client
async fn handle_client_message(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    account_id: &str,
    access_level: AccessLevel,
    msg: ClientMessage,
) {
    match msg {
        ClientMessage::Command { text, id } => {
            // The verb alone: what players tell each other is private
            let verb = text.split_whitespace().next().unwrap_or_default();
            info!("Player {} command: {:.32}", player_id, verb);
            let id = id.filter(|id| !id.is_empty() && id.len() <= 64);
            // Already saved (a retry after a failover): not run again
            if let Some(ref id) = id
                && command_applied(state, universe_id, player_id, id).await
            {
                state
                    .connections
                    .send_to_player(
                        universe_id,
                        player_id,
                        ServerMessage::Done { id: id.clone() },
                    )
                    .await;
                return;
            }
            // Refused like a command that ends in an error: answered `done`,
            // so that it is not sent again
            if let Err(message) = within_limit(state, account_id) {
                let refusal = ServerMessage::Error { message };
                let done = id.map(|id| ServerMessage::Done { id });
                for reply in std::iter::once(refusal).chain(done) {
                    state
                        .connections
                        .send_to_player(universe_id, player_id, reply)
                        .await;
                }
                return;
            }

            // Echo the command back
            state
                .connections
                .send_to_player(
                    universe_id,
                    player_id,
                    ServerMessage::Echo {
                        command: text.clone(),
                    },
                )
                .await;

            // Parse and execute the command; hooks it triggers that should
            // follow the reply (e.g. on_enter after the room description)
            // run once the reply is queued. The whole command, hooks
            // included, is one change (db::run): one Raft entry.
            let saved = super::scripting::in_run_with(
                state,
                command_marker(universe_id, player_id, id.as_deref()),
                async {
                    let mut deferred = Vec::new();
                    let response = execute_command(
                        state,
                        universe_id,
                        player_id,
                        account_id,
                        access_level,
                        &text,
                        &mut deferred,
                    )
                    .await;
                    // A command that ends in an error keeps nothing it wrote
                    // on the way (the error is still the reply)
                    let failed = matches!(response, ServerMessage::Error { .. });
                    if !matches!(response, ServerMessage::Silent) {
                        state
                            .connections
                            .send_to_player(universe_id, player_id, response)
                            .await;
                    }
                    if failed {
                        return Err(COMMAND_FAILED.to_string());
                    }
                    for hook in deferred {
                        run_hook(state, universe_id, hook).await;
                    }
                    Ok::<(), String>(())
                },
            )
            .await;
            // Finished: saved, or refused with an error (nothing kept). A
            // command that failed to commit (e.g. leadership lost) gets no
            // done, so a gateway retries it after the failover.
            let finished = match &saved {
                Ok(()) => true,
                Err(e) => e == COMMAND_FAILED,
            };
            if let (true, Some(id)) = (finished, id) {
                state
                    .connections
                    .send_to_player(universe_id, player_id, ServerMessage::Done { id })
                    .await;
            }
            if let Err(e) = saved.as_ref().map_err(|e| e.as_str()) {
                if e == COMMAND_FAILED {
                    return;
                }
                warn!("command by {} not saved: {}", player_id, e);
                state
                    .connections
                    .send_to_player(
                        universe_id,
                        player_id,
                        ServerMessage::Error {
                            message: "Your last command could not be saved.".to_string(),
                        },
                    )
                    .await;
            }
        }
        ClientMessage::Ping | ClientMessage::SubscribeScene => {
            // Just keep the connection alive, no response needed
        }
        ClientMessage::Confirm { id, accept } => {
            let reply = match within_limit(state, account_id) {
                Ok(()) => super::payments::answer(
                    state,
                    universe_id,
                    account_id,
                    player_id,
                    Some(&id),
                    accept,
                )
                .await
                .unwrap_or_else(|| ServerMessage::Error {
                    message: "There is no such payment request (it may have expired).".to_string(),
                }),
                Err(message) => ServerMessage::Error { message },
            };
            state
                .connections
                .send_to_player(universe_id, player_id, reply)
                .await;
        }
    }
}

/// A command whose reply was an error (already sent): its run is undone
const COMMAND_FAILED: &str = "command failed";

/// How long a command id is remembered (a retry comes within seconds)
const COMMAND_ID_TTL_MS: i64 = 10 * 60 * 1000;

/// Whether this player's command with this id was saved already (ids are
/// per player: nobody can claim another player's)
async fn command_applied(state: &AppState, universe_id: &str, player_id: &str, id: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM applied_commands
         WHERE universe_id = ? AND player_id = ? AND command_id = ?",
    )
    .bind(universe_id)
    .bind(player_id)
    .bind(id)
    .fetch_optional(state.db.pool())
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Statements leading a command's batch when it has an id: the id is
/// recorded with it (a duplicate fails the batch), and ids past their
/// deadline go
fn command_marker(
    universe_id: &str,
    player_id: &str,
    id: Option<&str>,
) -> Vec<crate::db::run::Statement> {
    let Some(id) = id else {
        return Vec::new();
    };
    let now = crate::combat::now_ms() as i64;
    vec![
        (
            "DELETE FROM applied_commands WHERE universe_id = ? AND expires_at < ?".to_string(),
            vec![universe_id.into(), now.into()],
        ),
        (
            "INSERT INTO applied_commands (universe_id, player_id, command_id, expires_at)
             VALUES (?, ?, ?, ?)"
                .to_string(),
            vec![
                universe_id.into(),
                player_id.into(),
                id.into(),
                (now + COMMAND_ID_TTL_MS).into(),
            ],
        ),
    ]
}

/// Everything after a command's verb, verbatim apart from surrounding
/// whitespace (for commands whose argument is free text, like eval)
fn args_after_verb(command: &str) -> &str {
    command
        .trim()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim_start())
        .unwrap_or("")
}

/// Name shown to other players: the player object's `name`, else "Someone"
pub(super) async fn display_name(state: &AppState, universe_id: &str, player_id: &str) -> String {
    match state.object_store.get(universe_id, player_id).await {
        Ok(Some(obj)) => obj
            .properties
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Someone")
            .to_string(),
        _ => "Someone".to_string(),
    }
}

/// Count one request of the account's against the command limit, or say why
/// it is refused
fn within_limit(state: &AppState, account_id: &str) -> Result<(), String> {
    state
        .commands
        .check(account_id)
        .map_err(|_| "Slow down: too many commands.".to_string())
}

/// Largest message taken from a client (bytes): room for a long `eval`
const MAX_CLIENT_MESSAGE: usize = 256 * 1024;

/// How long a client may take to accept one message
pub(super) const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a kicked client has to take the reason
const GOODBYE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Tell a client why its session ends, without waiting for one that stopped
/// reading
async fn send_goodbye(socket: &mut SessionIo, message: String) {
    if let Ok(json) = serde_json::to_string(&ServerMessage::Kicked { message }) {
        let _ = tokio::time::timeout(GOODBYE_TIMEOUT, socket.send(json)).await;
    }
}

/// Send the player's numbers if they differ from the `last` ones sent.
/// False once the socket is gone.
async fn send_new_vitals(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    player_id: &str,
    last: &mut Option<Vitals>,
    socket: &mut SessionIo,
) -> bool {
    let Ok(Some(player)) = state.object_store.get(universe_id, player_id).await else {
        return true;
    };
    let now = super::player_commands::vitals(state, universe_id, account_id, &player).await;
    if last.as_ref() == Some(&now) {
        return true;
    }
    *last = Some(now.clone());
    match serde_json::to_string(&ServerMessage::Status { vitals: now }) {
        Ok(json) => socket.send(json).await,
        Err(_) => true,
    }
}

/// Refresh from committed player location. A script can change it before
/// its move notification reaches the in-memory session.
async fn current_scene(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
) -> anyhow::Result<Option<RoomScene>> {
    let Some(room_id) = state
        .object_store
        .get(universe_id, player_id)
        .await?
        .and_then(|p| p.parent_id)
    else {
        return Ok(None);
    };
    let Some(room) = state.object_store.get(universe_id, &room_id).await? else {
        return Ok(None);
    };
    Ok(Some(describe_scene(state, &room).await?))
}

/// Build a Room message from a room object
/// A player viewing a room can start its first background generation.
pub(crate) async fn build_room_message(
    state: &AppState,
    universe_id: &str,
    room_id: &str,
    account_id: Option<&str>,
) -> Option<ServerMessage> {
    // Get room object
    let room = state.object_store.get(universe_id, room_id).await.ok()??;

    if let Some(account) = account_id {
        super::art::generate_on_visit(state, &room, account).await;
    }
    Some(ServerMessage::Room {
        scene: describe_scene(state, &room).await.ok()?,
    })
}

async fn describe_scene(
    state: &AppState,
    room: &crate::objects::Object,
) -> anyhow::Result<RoomScene> {
    let name = room
        .properties
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Room")
        .to_string();

    let description = room
        .properties
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("You see nothing special.")
        .to_string();

    // Extract exits (keys of the exits object)
    let exits: Vec<String> = room
        .properties
        .get("exits")
        .and_then(|v| v.as_object())
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();

    let objects = state
        .object_store
        .scene_contents(&room.universe_id, &room.id)
        .await?;
    let classes = state.classes.read().await;
    let mut contents = Vec::new();
    let mut entities = Vec::new();
    for (object, online) in objects {
        let kind = if classes.is_a(&room.universe_id, &object.class, "player") {
            if !online {
                continue;
            }
            SceneKind::Player
        } else if classes.is_a(&room.universe_id, &object.class, "living") {
            SceneKind::Creature
        } else {
            SceneKind::Object
        };
        if let Some(name) = object.get_string("name") {
            contents.push(name.to_string());
        }
        let sprite = object
            .get_string("sprite_hash")
            .map(str::to_owned)
            .or_else(|| {
                let properties = classes.resolve_properties(&room.universe_id, &object.class);
                properties.get("sprite_hash")?.as_str().map(str::to_owned)
            });
        entities.push(SceneEntity {
            name: object
                .get_string("name")
                .unwrap_or(&object.class)
                .to_string(),
            description: object
                .get_string("description")
                .map(|text| text.chars().take(300).collect()),
            image_hash: sprite,
            image_pending: state.image_jobs.contains(&room.universe_id, &object.id),
            id: object.id,
            kind,
        });
    }

    Ok(RoomScene {
        id: room.id.clone(),
        name,
        description,
        exits,
        contents,
        image_hash: room.get_string("image_hash").map(str::to_owned),
        entities,
        image_pending: state.image_jobs.contains(&room.universe_id, &room.id),
    })
}

/// An object hook to run on behalf of a player
struct Hook {
    /// Object whose attached code handles the hook
    object_id: String,
    /// Room the hook happens in (room context for the script)
    room_id: Option<String>,
    /// Handler name, e.g. "on_enter"
    method: &'static str,
    /// Handler argument table (object_id and actor_id are always set)
    args: serde_json::Value,
}

impl Hook {
    fn new(
        object_id: &str,
        room_id: Option<&str>,
        method: &'static str,
        actor_id: &str,
        mut args: serde_json::Value,
    ) -> Self {
        if let Some(map) = args.as_object_mut() {
            map.insert("object_id".into(), object_id.into());
            map.insert("actor_id".into(), actor_id.into());
            // Room hooks name what moved; for a player's own move that is
            // the player (Lua moves pass it explicitly, see scripting.rs)
            if matches!(method, "on_enter" | "on_leave") && !map.contains_key("moved_id") {
                map.insert("moved_id".into(), actor_id.into());
            }
            if let Some(room) = room_id {
                map.insert("room_id".into(), room.into());
            }
        }
        Self {
            object_id: object_id.to_string(),
            room_id: room_id.map(str::to_string),
            method,
            args,
        }
    }
}

/// Run an object hook triggered by a player. The hook runs as the
/// object's owner (see scripting::invoke_handler); errors are logged.
async fn run_hook(state: &AppState, universe_id: &str, hook: Hook) {
    // Entering a room: aggressive NPCs there notice (api/combat.rs)
    let entered = if hook.method == "on_enter" {
        match (hook.room_id.clone(), hook.args["moved_id"].as_str()) {
            (Some(room), Some(moved)) => {
                super::combat::arrival(state, universe_id, moved, &room).await;
                Some((
                    moved.to_string(),
                    hook.args["from"].as_str().map(str::to_string),
                    room,
                    hook.args["actor_id"].as_str().map(str::to_string),
                ))
            }
            _ => None,
        }
    } else {
        None
    };
    if let Err(e) = scripting::invoke_handler(
        state,
        universe_id,
        &hook.object_id,
        hook.room_id,
        hook.method,
        hook.args,
    )
    .await
    {
        warn!("{} hook on {} failed: {}", hook.method, hook.object_id, e);
    }
    // Then regions crossed, on_init, on_move
    if let Some((moved, from, to, actor)) = entered {
        super::combat::move_extras(
            state,
            universe_id,
            &moved,
            from.as_deref(),
            Some(&to),
            actor.as_deref(),
            None,
        )
        .await;
    }
}

/// Parse and execute a player command
async fn execute_command(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    account_id: &str,
    access_level: AccessLevel,
    command: &str,
    deferred: &mut Vec<Hook>,
) -> ServerMessage {
    let parts: Vec<&str> = command.split_whitespace().collect();

    if parts.is_empty() {
        return ServerMessage::Output {
            text: "What?".to_string(),
        };
    }

    let verb = parts[0].to_lowercase();

    // Built-ins added later than custom verbs could exist under their names:
    // for these, an object's or room's own verb comes first (never for
    // safety commands such as pvp or flee, or for tell, whose words are
    // private; and never with the wallet)
    let soft = matches!(
        verb.as_str(),
        "wield"
            | "wear"
            | "unwield"
            | "remove"
            | "equipment"
            | "eq"
            | "who"
            | "give"
            | "use"
            | "examine"
            | "x"
            | "score"
            | "emote"
            | "me"
            | "shout"
    ) || (matches!(verb.as_str(), "get" | "take") && command.contains(" from "));
    if soft {
        let args = parts[1..].join(" ");
        if let Some(reply) = dispatch_custom_verb(
            state,
            universe_id,
            player_id,
            account_id,
            access_level,
            &verb,
            &args,
            true,
        )
        .await
        {
            // A failing shadow verb falls back to the built-in
            if !matches!(reply, ServerMessage::Error { .. }) {
                return reply;
            }
        }
    }

    match verb.as_str() {
        "look" | "l" if parts.len() > 1 => {
            let target = args_after_verb(command);
            super::player_commands::examine(state, universe_id, account_id, player_id, target).await
        }
        "examine" | "x" => {
            let target = args_after_verb(command);
            super::player_commands::examine(state, universe_id, account_id, player_id, target).await
        }
        "score" => super::player_commands::score(state, universe_id, account_id, player_id).await,
        "tell" => {
            let args = args_after_verb(command);
            super::player_commands::tell(state, universe_id, player_id, args).await
        }
        "emote" | "me" => {
            let action = args_after_verb(command);
            super::player_commands::emote(state, universe_id, player_id, action).await
        }
        "shout" => {
            let message = args_after_verb(command);
            super::player_commands::shout(state, universe_id, player_id, message).await
        }
        "look" | "l" => {
            // Get player's current room
            if let Some(room_id) = state.connections.get_room_id(universe_id, player_id).await
                && let Some(room_msg) =
                    build_room_message(state, universe_id, &room_id, Some(account_id)).await
            {
                return room_msg;
            }
            ServerMessage::Output {
                text: "You are nowhere.".to_string(),
            }
        }
        "north" | "n" | "south" | "s" | "east" | "e" | "west" | "w" | "up" | "u" | "down" | "d" => {
            // Normalize direction
            let direction = match verb.as_str() {
                "n" => "north",
                "s" => "south",
                "e" => "east",
                "w" => "west",
                "u" => "up",
                "d" => "down",
                other => other,
            };

            // Get player's current room
            let current_room_id = match state.connections.get_room_id(universe_id, player_id).await
            {
                Some(id) => id,
                None => {
                    return ServerMessage::Output {
                        text: "You are nowhere.".to_string(),
                    };
                }
            };

            // Check if exit exists
            let dest_room_id = match state
                .object_store
                .get_exit(universe_id, &current_room_id, direction)
                .await
            {
                Ok(Some(dest)) => dest,
                _ => {
                    return ServerMessage::Output {
                        text: "You can't go that way.".to_string(),
                    };
                }
            };

            // Leaving hook runs before the move
            run_hook(
                state,
                universe_id,
                Hook::new(
                    &current_room_id,
                    Some(&current_room_id),
                    "on_leave",
                    player_id,
                    serde_json::json!({ "to": dest_room_id, "direction": direction }),
                ),
            )
            .await;

            // The hook may have moved the player (a trapdoor): its move
            // stands, and this walk is over (the player was shown the room)
            if state.connections.get_room_id(universe_id, player_id).await
                != Some(current_room_id.clone())
            {
                return ServerMessage::Silent;
            }

            // Update player's room in memory
            state
                .connections
                .update_room(universe_id, player_id, Some(dest_room_id.clone()))
                .await;

            // Sync to database
            if let Err(e) = state
                .player_manager
                .move_player(universe_id, player_id, &dest_room_id)
                .await
            {
                warn!("Failed to sync player location to DB: {}", e);
            }

            // Entering hook runs after the new room description is sent
            deferred.push(Hook::new(
                &dest_room_id,
                Some(&dest_room_id),
                "on_enter",
                player_id,
                serde_json::json!({ "from": current_room_id, "direction": direction }),
            ));

            // Return new room description
            if let Some(room_msg) =
                build_room_message(state, universe_id, &dest_room_id, Some(account_id)).await
            {
                return room_msg;
            }

            ServerMessage::Output {
                text: "You move but find yourself nowhere.".to_string(),
            }
        }
        "say" => {
            let message = args_after_verb(command);
            super::player_commands::say(state, universe_id, player_id, message).await
        }
        "kick" | "ban" | "unban" if access_level.can_admin() => {
            let args = args_after_verb(command);
            super::moderation::command(state, universe_id, account_id, &verb, args).await
        }
        "roomart" | "spriteart" => {
            let kind = if parts[0].eq_ignore_ascii_case("roomart") {
                ArtKind::Background
            } else {
                ArtKind::Sprite
            };
            match super::art::command(
                state,
                universe_id,
                account_id,
                player_id,
                kind,
                args_after_verb(command),
            )
            .await
            {
                Ok(text) => ServerMessage::Output { text },
                Err(message) => ServerMessage::Error { message },
            }
        }
        "help" => {
            let mut text = String::from(
                "Commands: look [thing], examine <thing>, north/south/east/west/up/down, \
                 say <message>, tell <player> <message>, shout <message>, emote <action>, score, \
                 get/take <item> [from <container>], drop <item>, inventory/i, give <item> to <someone>, use <item> [on <target>], attack/kill <target>, flee, wield/wear/remove/equipment, pvp on/off, who, quit, help. \
                 Objects may offer their own verbs (e.g. 'pull lever').",
            );
            if access_level >= AccessLevel::Builder {
                text.push_str(
                    "\nBuilder: create <type> <path> \"<name>\" [\"<description>\"] [key=value ...], roomart [--reference] [art direction], spriteart <object path> [--reference] [art direction]",
                );
            }
            if access_level >= AccessLevel::Wizard {
                text.push_str("\nWizard: eval <lua>, goto <room_id>, setportal [room_id]");
            }
            if access_level.can_admin() {
                text.push_str(
                    "\nAdmin: kick <player> [reason], ban <player> [reason], unban <player>",
                );
            }
            ServerMessage::Output { text }
        }
        "get" | "take" => {
            // Get item name from args
            let item_name = if parts.len() > 1 {
                parts[1..].join(" ")
            } else {
                return ServerMessage::Error {
                    message: "Take what?".to_string(),
                };
            };

            // "get <item> from <container>" takes out of a container
            if let Some((item, container)) = item_name.split_once(" from ") {
                return execute_lua_with_args(
                    state,
                    universe_id,
                    account_id,
                    "local pid, item, from = ...; return Commands.take_from(pid, item, from).message",
                    vec![
                        player_id.to_string(),
                        item.trim().to_string(),
                        container.trim().to_string(),
                    ],
                )
                .await;
            }

            // Execute Commands.take() via Lua
            // Arguments are passed as values, never spliced into the source
            execute_lua_with_args(
                state,
                universe_id,
                account_id,
                "local pid, item = ...; return Commands.take(pid, item).message",
                vec![player_id.to_string(), item_name],
            )
            .await
        }
        "drop" => {
            // Get item name from args
            let item_name = if parts.len() > 1 {
                parts[1..].join(" ")
            } else {
                return ServerMessage::Error {
                    message: "Drop what?".to_string(),
                };
            };

            // Execute Commands.drop() via Lua
            // Arguments are passed as values, never spliced into the source
            execute_lua_with_args(
                state,
                universe_id,
                account_id,
                "local pid, item = ...; return Commands.drop(pid, item).message",
                vec![player_id.to_string(), item_name],
            )
            .await
        }
        "inventory" | "inv" | "i" => {
            // Execute Commands.inventory() via Lua
            execute_lua_with_args(
                state,
                universe_id,
                account_id,
                "local pid = ...; return Commands.inventory(pid).message",
                vec![player_id.to_string()],
            )
            .await
        }
        "goto" => {
            // Wizard+ only
            if access_level < AccessLevel::Wizard {
                return ServerMessage::Error {
                    message: "Permission denied: wizard+ required for goto".to_string(),
                };
            }

            // Get room_id from args
            let room_id = if parts.len() > 1 {
                parts[1].to_string()
            } else {
                return ServerMessage::Error {
                    message: "Usage: goto <room_id>".to_string(),
                };
            };

            // Verify room exists (in this universe)
            match state.object_store.get(universe_id, &room_id).await {
                Ok(Some(room)) if room.class == "room" => {
                    let from = state.connections.get_room_id(universe_id, player_id).await;
                    if let Some(ref from_id) = from {
                        run_hook(
                            state,
                            universe_id,
                            Hook::new(
                                from_id,
                                Some(from_id),
                                "on_leave",
                                player_id,
                                serde_json::json!({ "to": room_id }),
                            ),
                        )
                        .await;
                        // A hook that moved the player wins over the goto
                        if state.connections.get_room_id(universe_id, player_id).await
                            != Some(from_id.clone())
                        {
                            return ServerMessage::Silent;
                        }
                    }

                    // Update player's room, in the session and the player
                    // object, which get/drop and respawn use
                    state
                        .connections
                        .update_room(universe_id, player_id, Some(room_id.clone()))
                        .await;
                    if let Err(e) = state
                        .player_manager
                        .move_player(universe_id, player_id, &room_id)
                        .await
                    {
                        warn!("Failed to sync player location to DB: {}", e);
                    }
                    deferred.push(Hook::new(
                        &room_id,
                        Some(&room_id),
                        "on_enter",
                        player_id,
                        serde_json::json!({ "from": from }),
                    ));

                    // Return room description
                    if let Some(room_msg) =
                        build_room_message(state, universe_id, &room_id, Some(account_id)).await
                    {
                        return room_msg;
                    }
                    ServerMessage::Output {
                        text: "Teleported but room has no description.".to_string(),
                    }
                }
                Ok(Some(_)) => ServerMessage::Error {
                    message: format!("Object {} is not a room.", room_id),
                },
                Ok(None) => ServerMessage::Error {
                    message: format!("Room not found: {}", room_id),
                },
                Err(e) => ServerMessage::Error {
                    message: format!("Error looking up room: {}", e),
                },
            }
        }
        "setportal" => {
            // Wizard+ only
            if access_level < AccessLevel::Wizard {
                return ServerMessage::Error {
                    message: "Permission denied: wizard+ required for setportal".to_string(),
                };
            }

            // Get room_id from args or current room
            let room_id = if parts.len() > 1 {
                parts[1].to_string()
            } else {
                match state.connections.get_room_id(universe_id, player_id).await {
                    Some(id) => id,
                    None => {
                        return ServerMessage::Error {
                            message:
                                "You are nowhere. Use 'setportal <room_id>' to specify a room."
                                    .to_string(),
                        };
                    }
                }
            };

            // Verify room exists (in this universe)
            match state.object_store.get(universe_id, &room_id).await {
                Ok(Some(room)) if room.class == "room" => {
                    // Set portal
                    if let Err(e) = state.object_store.set_portal(universe_id, &room_id).await {
                        return ServerMessage::Error {
                            message: format!("Failed to set portal: {}", e),
                        };
                    }

                    let room_name = room
                        .properties
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown Room");

                    ServerMessage::Output {
                        text: format!("Portal set to: {} ({})", room_name, room_id),
                    }
                }
                Ok(Some(_)) => ServerMessage::Error {
                    message: format!("Object {} is not a room.", room_id),
                },
                Ok(None) => ServerMessage::Error {
                    message: format!("Room not found: {}", room_id),
                },
                Err(e) => ServerMessage::Error {
                    message: format!("Error looking up room: {}", e),
                },
            }
        }
        "eval" => {
            // Wizard+ only
            if access_level < AccessLevel::Wizard {
                return ServerMessage::Error {
                    message: "Permission denied: wizard+ required for eval".to_string(),
                };
            }

            let code = args_after_verb(command);
            if code.is_empty() {
                return ServerMessage::Error {
                    message: "Usage: eval <lua code>".to_string(),
                };
            }

            // Execute Lua code
            execute_lua(state, universe_id, account_id, code).await
        }
        "attack" | "kill" => {
            // Get target name from args
            let target_name = if parts.len() > 1 {
                parts[1..].join(" ").to_lowercase()
            } else {
                return ServerMessage::Error {
                    message: "Attack what?".to_string(),
                };
            };

            // Get player's current room
            let room_id = match state.connections.get_room_id(universe_id, player_id).await {
                Some(id) => id,
                None => {
                    return ServerMessage::Error {
                        message: "You are nowhere.".to_string(),
                    };
                }
            };

            // Find target in room
            let contents = state
                .object_store
                .get_contents(universe_id, &room_id)
                .await
                .unwrap_or_default();

            // Never yourself; an exact name match beats a partial one
            let name_of = |obj: &crate::objects::Object| {
                obj.properties
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|n| n.to_lowercase())
            };
            let others: Vec<_> = contents.iter().filter(|o| o.id != player_id).collect();
            let target = others
                .iter()
                .find(|o| name_of(o).as_deref() == Some(target_name.as_str()))
                .or_else(|| {
                    others.iter().find(|o| {
                        name_of(o)
                            .map(|n| n.contains(&target_name))
                            .unwrap_or(false)
                    })
                })
                .copied();

            let target = match target {
                Some(t) => t,
                None => {
                    return ServerMessage::Error {
                        message: format!("You don't see '{}' here.", target_name),
                    };
                }
            };

            let target_id = target.id.clone();
            let target_display_name = target
                .properties
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("something")
                .to_string();

            // The engine's rules (combat setting, creatures, PvP)
            let Ok(Some(me)) = state.object_store.get(universe_id, player_id).await else {
                return ServerMessage::Error {
                    message: "You have no body to fight with.".to_string(),
                };
            };
            if let Err(reason) = super::combat::fight_allowed(state, universe_id, &me, target).await
            {
                return ServerMessage::Error { message: reason };
            }

            // Serialized with every HP and effect writer; the target is read
            // again under it: HP must not be computed from a stale row
            let _writes = state.effects.write_guard().await;
            let Ok(Some(target)) = state.object_store.get(universe_id, &target_id).await else {
                return ServerMessage::Error {
                    message: format!("You don't see {} here.", target_display_name),
                };
            };
            let target = &target;
            // It may have died or left since it was picked (another
            // attacker got there first): nothing to fight
            let alive = target
                .properties
                .get("hp")
                .and_then(|v| v.as_i64())
                .is_none_or(|hp| hp > 0);
            if target.parent_id.as_deref() != Some(room_id.as_str()) {
                return ServerMessage::Error {
                    message: format!("You don't see {} here.", target_display_name),
                };
            }
            if !alive {
                return ServerMessage::Error {
                    message: format!("{} is already dead.", target_display_name),
                };
            }

            // Stats come from the object rows, the single source of truth
            let Ok(Some(attacker_obj)) = state.object_store.get(universe_id, player_id).await
            else {
                return ServerMessage::Error {
                    message: "You have no body to fight with.".to_string(),
                };
            };

            // A stunned or paralyzed attacker cannot act
            let now = crate::combat::now_ms();
            if !state.effects.get(universe_id, player_id).await.can_act(now) {
                return ServerMessage::Error {
                    message: "You are stunned and cannot act.".to_string(),
                };
            }

            // Already fighting: rounds set the pace, so retyping attack only
            // switches target (no extra blow)
            match super::combat::current_target(state, universe_id, player_id).await {
                Ok(Some(current)) if current == target_id => {
                    return ServerMessage::Output {
                        text: format!("You are already fighting {}.", target_display_name),
                    };
                }
                Ok(Some(_)) => {
                    return match super::combat::retarget(
                        state,
                        universe_id,
                        player_id,
                        &target_id,
                        now,
                    )
                    .await
                    {
                        Ok(()) => ServerMessage::Output {
                            text: format!("You turn to fight {}.", target_display_name),
                        },
                        Err(e) => ServerMessage::Error {
                            message: format!("Attack failed: {}", e),
                        },
                    };
                }
                Ok(None) => {}
                Err(e) => {
                    return ServerMessage::Error {
                        message: format!("Attack failed: {}", e),
                    };
                }
            }

            // Paced: a full round since the last blow (fleeing and coming
            // back cannot add blows)
            if !super::combat::ready_to_strike(state, universe_id, &attacker_obj, now).await {
                return ServerMessage::Output {
                    text: "You are not ready to strike again.".to_string(),
                };
            }

            // The first blow now; then a round each way every
            // combat_round_ms until the fight ends (api/combat.rs)
            let blow =
                match super::combat::strike(state, universe_id, &attacker_obj, target, now).await {
                    Ok(blow) => blow,
                    Err(e) => {
                        return ServerMessage::Error {
                            message: format!("Attack failed: {}", e),
                        };
                    }
                };
            let death = if blow.killed {
                let dead = state
                    .object_store
                    .get(universe_id, &target_id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| target.clone());
                match super::combat::death(state, universe_id, &dead, Some(&attacker_obj), now)
                    .await
                {
                    Ok(d) => Some(d),
                    Err(e) => {
                        return ServerMessage::Error {
                            message: format!("Attack failed: {}", e),
                        };
                    }
                }
            } else {
                if let Err(e) =
                    super::combat::engage(state, universe_id, player_id, &target_id, now).await
                {
                    return ServerMessage::Error {
                        message: format!("Attack failed: {}", e),
                    };
                }
                None
            };
            drop(_writes);
            if let Some(damage) = blow.damage {
                let hook = Hook::new(
                    &target_id,
                    Some(&room_id),
                    "on_damage",
                    player_id,
                    serde_json::json!({ "attacker_id": player_id, "damage": damage }),
                );
                // A killing blow's on_damage runs before on_death
                if death.is_some() {
                    run_hook(state, universe_id, hook).await;
                } else {
                    deferred.push(hook);
                }
            }

            // Onlookers get a third-person summary; the attacker the details
            state
                .connections
                .broadcast_room_except(
                    universe_id,
                    &room_id,
                    &[player_id, &target_id],
                    ServerMessage::Output {
                        text: blow.room_text,
                    },
                )
                .await;
            // (nobody, if the target is a creature)
            let felt = ServerMessage::Output {
                text: blow.target_text,
            };
            let connections = &state.connections;
            connections
                .send_to_player(universe_id, &target_id, felt)
                .await;
            state
                .connections
                .send_to_player(
                    universe_id,
                    player_id,
                    ServerMessage::Output {
                        text: blow.attacker_text,
                    },
                )
                .await;
            if let Some(ref d) = death {
                super::combat::report_death(state, universe_id, d).await;
            }
            ServerMessage::Silent
        }
        "wield" => {
            super::equipment::equip(
                state,
                universe_id,
                player_id,
                args_after_verb(command),
                true,
            )
            .await
        }
        "wear" => {
            super::equipment::equip(
                state,
                universe_id,
                player_id,
                args_after_verb(command),
                false,
            )
            .await
        }
        "unwield" => super::equipment::unequip(state, universe_id, player_id, None).await,
        "remove" => {
            super::equipment::unequip(
                state,
                universe_id,
                player_id,
                Some(args_after_verb(command)),
            )
            .await
        }
        "equipment" | "eq" => super::equipment::list(state, universe_id, player_id).await,
        "flee" => {
            use crate::lua::engine::Engine;
            let engine = super::combat::CombatEngine {
                state: state.clone(),
            };
            match engine.flee(universe_id, player_id).await {
                Ok(dir) => ServerMessage::Output {
                    text: format!("You flee {}!", dir),
                },
                Err(reason) => ServerMessage::Output { text: reason },
            }
        }
        "who" => {
            let mut names = Vec::new();
            for (pid, _) in state.connections.player_rooms(universe_id).await {
                let name = state
                    .object_store
                    .get(universe_id, &pid)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|p| p.get_string("name").map(str::to_string))
                    .unwrap_or(pid);
                names.push(name);
            }
            names.sort();
            ServerMessage::Output {
                text: format!("Players here ({}): {}", names.len(), names.join(", ")),
            }
        }
        "quit" => {
            // Goodbye first, then the session ends (the disconnect is
            // handled at once)
            state
                .connections
                .send_to_player(
                    universe_id,
                    player_id,
                    ServerMessage::Output {
                        text: "Goodbye.".to_string(),
                    },
                )
                .await;
            state
                .connections
                .send_to_player(universe_id, player_id, ServerMessage::Quit)
                .await;
            ServerMessage::Silent
        }
        "give" => {
            let args = args_after_verb(command);
            let Some((item, target)) = args.split_once(" to ") else {
                return ServerMessage::Error {
                    message: "Usage: give <item> to <someone>".to_string(),
                };
            };
            execute_lua_with_args(
                state,
                universe_id,
                account_id,
                "local pid, item, target = ...; return Commands.give(pid, item, target).message",
                vec![
                    player_id.to_string(),
                    item.trim().to_string(),
                    target.trim().to_string(),
                ],
            )
            .await
        }
        "use" => {
            let args = args_after_verb(command);
            if args.is_empty() {
                return ServerMessage::Error {
                    message: "Use what?".to_string(),
                };
            }
            let (item, target) = match args.split_once(" on ") {
                Some((i, t)) => (i.trim().to_string(), t.trim().to_string()),
                None => (args.trim().to_string(), String::new()),
            };
            execute_lua_with_args(
                state,
                universe_id,
                account_id,
                "local pid, item, target = ...; if target == '' then target = nil end; return Commands.use(pid, item, target).message",
                vec![player_id.to_string(), item, target],
            )
            .await
        }
        "pvp" => {
            // Flag yourself for player combat (counts under pvp_policy
            // "flagged")
            let on = match parts.get(1).map(|s| s.to_lowercase()).as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => {
                    let flagged = state
                        .object_store
                        .get(universe_id, player_id)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|me| me.get_bool("pvp"))
                        .unwrap_or(false);
                    return ServerMessage::Output {
                        text: format!(
                            "PvP is {} for you. Usage: pvp on|off",
                            if flagged { "on" } else { "off" }
                        ),
                    };
                }
            };
            let statement = match crate::objects::ObjectStore::set_properties_statement(
                universe_id,
                player_id,
                &[("pvp", serde_json::json!(on))],
            ) {
                Ok(s) => s,
                Err(e) => {
                    return ServerMessage::Error {
                        message: format!("Could not change PvP: {}", e),
                    };
                }
            };
            match state.object_store.execute_batch(vec![statement]).await {
                Ok(()) => ServerMessage::Output {
                    text: format!("PvP {}.", if on { "on" } else { "off" }),
                },
                Err(e) => ServerMessage::Error {
                    message: format!("Could not change PvP: {}", e),
                },
            }
        }
        "create" => {
            // Builder+ only
            if access_level < AccessLevel::Builder {
                return ServerMessage::Error {
                    message: "Permission denied: builder+ required for create".to_string(),
                };
            }

            let args = args_after_verb(command);
            if args.is_empty() {
                return ServerMessage::Error {
                    message:
                        "Usage: create <type> <path> \"<name>\" [\"<description>\"] [key=value ...]"
                            .to_string(),
                };
            };

            // Execute create command
            execute_create_command(state, universe_id, account_id, access_level, args).await
        }
        // Typed answers to the latest payment prompt (text clients); with
        // none pending they are ordinary words for custom verbs
        "yes" | "no" if parts.len() == 1 => {
            match super::payments::answer(
                state,
                universe_id,
                account_id,
                player_id,
                None,
                verb == "yes",
            )
            .await
            {
                Some(reply) => reply,
                None => match dispatch_custom_verb(
                    state,
                    universe_id,
                    player_id,
                    account_id,
                    access_level,
                    &verb,
                    "",
                    false,
                )
                .await
                {
                    Some(reply) => reply,
                    None => ServerMessage::Output {
                        text: format!("Unknown command: {}", verb),
                    },
                },
            }
        }
        _ => {
            let args = parts[1..].join(" ");
            match dispatch_custom_verb(
                state,
                universe_id,
                player_id,
                account_id,
                access_level,
                &verb,
                &args,
                false,
            )
            .await
            {
                Some(reply) => reply,
                None => ServerMessage::Output {
                    text: format!("Unknown command: {}", verb),
                },
            }
        }
    }
}

/// Run a verb registered with game.add_action, if one is in scope.
///
/// Candidates, in order: actions registered for the player's room, then
/// object actions on inventory items, on objects in the room, and on the
/// room itself. When the player names a target ("pull lever"), a candidate
/// whose object name contains it wins; otherwise the first candidate does.
/// The handler runs as the object's owner and gets {verb, args, actor_id,
/// object_id, room_id}; a string result becomes the reply.
#[allow(clippy::too_many_arguments)] // the dispatch context, one flag
async fn dispatch_custom_verb(
    state: &AppState,
    universe_id: &str,
    player_id: &str,
    player_account: &str,
    access_level: AccessLevel,
    verb: &str,
    args: &str,
    shadows_builtin: bool,
) -> Option<ServerMessage> {
    let room_id = state.connections.get_room_id(universe_id, player_id).await;

    let mut nearby: Vec<String> = Vec::new();
    if let Ok(items) = state
        .object_store
        .get_contents(universe_id, player_id)
        .await
    {
        nearby.extend(items.into_iter().map(|o| o.id));
    }
    if let Some(ref room) = room_id {
        if let Ok(objs) = state.object_store.get_contents(universe_id, room).await {
            nearby.extend(objs.into_iter().map(|o| o.id));
        }
        nearby.push(room.clone());
    }
    // Room actions only count when their object is actually nearby
    let mut candidates = Vec::new();
    if let Some(ref room) = room_id {
        candidates.extend(
            state
                .actions
                .get_room_actions(universe_id, room, verb)
                .await
                .into_iter()
                .filter(|a| nearby.contains(&a.object_id)),
        );
    }
    for object_id in &nearby {
        if let Some(action) = state
            .actions
            .get_object_action(universe_id, object_id, verb)
            .await
        {
            candidates.push(action);
        }
    }
    // Never dispatch to private handlers or engine hooks
    candidates.retain(|a| !crate::lua::is_private_handler(&a.method));
    if candidates.is_empty() {
        return None;
    }

    // Prefer the candidate the player named: an exact name first, else one
    // whose name the words contain (or that contains them)
    let wanted = args.trim().to_lowercase();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    if !wanted.is_empty() {
        for action in &candidates {
            if let Ok(Some(obj)) = state.object_store.get(universe_id, &action.object_id).await {
                let name = obj
                    .properties
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_lowercase();
                if name.is_empty() {
                    continue;
                }
                if name == wanted {
                    exact.push(action.clone());
                } else if wanted.contains(&name) || name.contains(&wanted) {
                    fuzzy.push(action.clone());
                }
            }
        }
    }
    let objects = |list: &[crate::lua::Action]| {
        let mut ids: Vec<&str> = list.iter().map(|a| a.object_id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    };
    // The player's wallet goes only to an object they clearly picked: the
    // only one offering the verb, their exact name for it, or the single
    // match. Otherwise another builder's look-alike could capture the verb
    // and bill them; the handler still runs, with no paying player.
    let (chosen, mut picked) = if objects(&candidates) == 1 {
        (candidates[0].clone(), true)
    } else if objects(&exact) == 1 {
        (exact[0].clone(), true)
    } else if exact.is_empty() && objects(&fuzzy) == 1 {
        (fuzzy[0].clone(), true)
    } else {
        let first = exact.first().or(fuzzy.first()).unwrap_or(&candidates[0]);
        (first.clone(), false)
    };
    // A verb shadowing a built-in (the player may have meant the built-in)
    // never gets the player's wallet
    if shadows_builtin {
        picked = false;
    }

    let handler_args = serde_json::json!({
        "verb": verb,
        "args": args,
        "actor_id": player_id,
        "object_id": chosen.object_id,
        "room_id": room_id,
    });
    // The player chose to run this verb: they pay for what it spends
    let result = scripting::invoke_verb_handler(
        state,
        universe_id,
        &chosen.object_id,
        room_id,
        &chosen.method,
        handler_args,
        picked.then_some(player_account),
    )
    .await;
    Some(match result {
        // nil or "" means the handler already said everything (game.send)
        Ok(Some(text)) if text != "nil" && !text.is_empty() => ServerMessage::Output { text },
        Ok(_) => ServerMessage::Silent,
        Err(message) => {
            warn!(
                "{} handler on {} failed: {}",
                verb, chosen.object_id, message
            );
            // Script internals are for builders' eyes only
            if access_level >= AccessLevel::Wizard {
                ServerMessage::Error { message }
            } else {
                ServerMessage::Error {
                    message: "Something went wrong.".to_string(),
                }
            }
        }
    })
}

/// Execute Lua code in sandbox with game API
async fn execute_lua(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    code: &str,
) -> ServerMessage {
    execute_lua_with_args(state, universe_id, account_id, code, Vec::new()).await
}

/// Execute a Lua chunk with `args` available as its varargs (`...`),
/// as the player's account, in the player's universe
pub(super) async fn execute_lua_with_args(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    code: &str,
    args: Vec<String>,
) -> ServerMessage {
    let ctx = ScriptContext {
        universe_id: universe_id.to_string(),
        user_id: Some(account_id.to_string()),
        room_id: None,
        object_id: None,
        payer: Some(account_id.to_string()),
    };
    match scripting::run_lua(state, &ctx, code, args, scripting::eval_config()).await {
        Ok(text) => ServerMessage::Output { text },
        Err(message) => ServerMessage::Error { message },
    }
}

/// Execute create command for builders
/// Syntax: <type> <path> "<name>" ["<description>"] [key=value ...]
async fn execute_create_command(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    access_level: AccessLevel,
    args: &str,
) -> ServerMessage {
    // Parse create arguments
    let parsed = match parse_create_args(args) {
        Ok(p) => p,
        Err(e) => {
            return ServerMessage::Error {
                message: format!("Parse error: {}", e),
            };
        }
    };

    // Check permission to create at this path
    let user_ctx = state
        .permissions
        .get_user_context(account_id, universe_id)
        .await;

    // Override access level from session (in case it's newer than cached)
    let user_ctx = crate::permissions::UserContext {
        access_level,
        ..user_ctx
    };

    let perm_result = state
        .permissions
        .check_create_permission(&user_ctx, &parsed.path);

    if !perm_result.is_allowed() {
        return ServerMessage::Error {
            message: format!(
                "Permission denied: no access to create at path {}",
                parsed.path
            ),
        };
    }

    // Create the object
    let mut obj = match crate::objects::Object::new_with_owner(
        &parsed.path,
        universe_id,
        &parsed.class,
        account_id,
    ) {
        Ok(o) => o,
        Err(e) => {
            return ServerMessage::Error {
                message: format!("Invalid path: {}", e),
            };
        }
    };

    // Set name property
    obj.set_property("name", serde_json::json!(parsed.name));

    // Set description if provided
    if let Some(desc) = parsed.description {
        obj.set_property("description", serde_json::json!(desc));
    }

    // Set parent_id if provided
    if let Some(parent) = parsed.parent_id {
        obj.parent_id = Some(parent);
    }

    // Set additional properties
    for (key, value) in parsed.properties {
        obj.set_property(&key, value);
    }

    // Store the object
    if let Err(e) = state.object_store.create(&obj).await {
        return ServerMessage::Error {
            message: format!("Failed to create object: {}", e),
        };
    }

    ServerMessage::Output {
        text: format!(
            "Created {} '{}' at {}",
            parsed.class, parsed.name, parsed.path
        ),
    }
}

/// Parsed create command arguments
struct CreateParams {
    class: String,
    path: String,
    name: String,
    description: Option<String>,
    parent_id: Option<String>,
    properties: std::collections::HashMap<String, serde_json::Value>,
}

/// Parse create command arguments
/// Syntax: <type> <path> "<name>" ["<description>"] [key=value ...]
fn parse_create_args(args: &str) -> Result<CreateParams, String> {
    let mut chars = args.chars().peekable();
    let mut tokens: Vec<String> = Vec::new();

    // Helper to skip whitespace
    fn skip_whitespace(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
    }

    // Tokenize: words and quoted strings
    while chars.peek().is_some() {
        skip_whitespace(&mut chars);
        if chars.peek().is_none() {
            break;
        }

        if chars.peek() == Some(&'"') {
            // Quoted string
            chars.next(); // consume opening quote
            let mut s = String::new();
            while let Some(&c) = chars.peek() {
                if c == '"' {
                    chars.next(); // consume closing quote
                    break;
                }
                if c == '\\' {
                    chars.next();
                    if let Some(&escaped) = chars.peek() {
                        s.push(escaped);
                        chars.next();
                    }
                } else {
                    s.push(c);
                    chars.next();
                }
            }
            tokens.push(s);
        } else {
            // Unquoted word
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                word.push(c);
                chars.next();
            }
            tokens.push(word);
        }
    }

    // Need at least: type, path, name
    if tokens.len() < 3 {
        return Err(
            "Usage: create <type> <path> \"<name>\" [\"<description>\"] [key=value ...]"
                .to_string(),
        );
    }

    let class = tokens[0].clone();
    let path = tokens[1].clone();
    let name = tokens[2].clone();

    let mut description = None;
    let mut parent_id = None;
    let mut properties = std::collections::HashMap::new();
    let mut idx = 3;

    // Check for optional description (next token without '=')
    if idx < tokens.len() && !tokens[idx].contains('=') {
        description = Some(tokens[idx].clone());
        idx += 1;
    }

    // Parse key=value pairs
    while idx < tokens.len() {
        let token = &tokens[idx];
        if let Some(eq_pos) = token.find('=') {
            let key = &token[..eq_pos];
            let val_str = &token[eq_pos + 1..];

            // Parse value - try numeric, then boolean, then string
            let value: serde_json::Value = if let Ok(n) = val_str.parse::<i64>() {
                serde_json::json!(n)
            } else if let Ok(n) = val_str.parse::<f64>() {
                serde_json::json!(n)
            } else if val_str == "true" {
                serde_json::json!(true)
            } else if val_str == "false" {
                serde_json::json!(false)
            } else {
                serde_json::json!(val_str)
            };

            if key == "parent" {
                parent_id = Some(val_str.to_string());
            } else {
                properties.insert(key.to_string(), value);
            }
        }
        idx += 1;
    }

    Ok(CreateParams {
        class,
        path,
        name,
        description,
        parent_id,
        properties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(
        player_id: &str,
        room: &str,
        cap: usize,
    ) -> (PlayerSession, mpsc::Receiver<ServerMessage>) {
        let (tx, rx) = mpsc::channel(cap);
        (
            PlayerSession {
                player_id: player_id.to_string(),
                account_id: String::new(),
                universe_id: "u".to_string(),
                room_id: Some(room.to_string()),
                sender: tx,
                kick: watch::channel(None).0,
                conn_id: 0,
            },
            rx,
        )
    }

    fn out(text: &str) -> ServerMessage {
        ServerMessage::Output {
            text: text.to_string(),
        }
    }

    /// A client that stops reading must not block senders or the session
    /// lock: messages to a full queue are dropped.
    #[tokio::test]
    async fn test_full_client_queue_does_not_block() {
        let conns = ConnectionManager::new();
        let (stuck, _stuck_rx) = session("stuck", "r", 1);
        let (ok, mut ok_rx) = session("ok", "r", 8);
        conns.register(stuck).await;
        conns.register(ok).await;

        let deliver = async {
            for i in 0..5 {
                conns
                    .broadcast_room_except("u", "r", &[], out(&format!("b{i}")))
                    .await;
                conns.send_to_player("u", "stuck", out("direct")).await;
            }
            // Writers still get the lock
            conns.update_room("u", "ok", Some("r2".to_string())).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), deliver)
            .await
            .expect("delivery must not block on a full client queue");

        assert!(matches!(ok_rx.recv().await, Some(ServerMessage::Output { text }) if text == "b0"));
    }

    /// A connection that took long to get here must not throw out one the
    /// player opened after it
    #[tokio::test]
    async fn test_older_connection_does_not_replace_a_newer() {
        let conns = ConnectionManager::new();
        let (mut newer, mut newer_rx) = session("p", "r", 1);
        newer.conn_id = 2;
        let (mut older, _older_rx) = session("p", "r", 1);
        older.conn_id = 1;
        conns.register(newer).await;
        conns.register(older).await;
        assert!(newer_rx.try_recv().is_err(), "the newer one was replaced");
        assert!(conns.unregister("u", "p", 2).await);
    }

    /// Sessions are per (universe, player); a replaced connection's
    /// unregister leaves the replacement in place
    #[tokio::test]
    async fn test_sessions_keyed_by_universe_and_connection() {
        let conns = ConnectionManager::new();
        let (mut a, _a_rx) = session("p", "r", 4);
        a.universe_id = "one".into();
        a.conn_id = 1;
        let (mut b, mut b_rx) = session("p", "r", 4);
        b.universe_id = "two".into();
        b.conn_id = 2;
        conns.register(a).await;
        conns.register(b).await;

        // A replacement connection in universe "one"
        let (mut a2, mut a2_rx) = session("p", "r", 4);
        a2.universe_id = "one".into();
        a2.conn_id = 3;
        conns.register(a2).await;
        conns.unregister("one", "p", 1).await; // the stale connection's cleanup

        conns.send_to_player("one", "p", out("to one")).await;
        conns.send_to_player("two", "p", out("to two")).await;
        assert!(matches!(a2_rx.try_recv(), Ok(ServerMessage::Output { text }) if text == "to one"));
        assert!(matches!(b_rx.try_recv(), Ok(ServerMessage::Output { text }) if text == "to two"));
    }

    /// A stale connection's unregister reports that it removed nothing
    #[tokio::test]
    async fn test_unregister_reports_replacement() {
        let conns = ConnectionManager::new();
        let (mut a, _a_rx) = session("p", "r", 4);
        a.universe_id = "u".into();
        a.conn_id = 1;
        conns.register(a).await;
        let (mut a2, _a2_rx) = session("p", "r", 4);
        a2.universe_id = "u".into();
        a2.conn_id = 2;
        conns.register(a2).await;
        assert!(
            !conns.unregister("u", "p", 1).await,
            "replaced: nothing removed"
        );
        assert!(conns.unregister("u", "p", 2).await);
    }

    /// An expired disconnect is not handled for a player who is connected
    /// again, even if the reconnect raced past the cancel
    #[tokio::test]
    async fn test_expired_disconnect_skips_connected_player() {
        let conns = ConnectionManager::new();
        let (_rx, disconnect_id) = conns.schedule_disconnect("u", "p").await;
        // A new connection registers without having cancelled anything
        let (mut s, _s_rx) = session("p", "r", 4);
        s.universe_id = "u".into();
        conns.register(s).await;
        assert!(
            !conns
                .claim_expired_disconnect("u", "p", disconnect_id)
                .await
        );

        // With nobody connected, the matching disconnect is claimed once
        let (_rx, disconnect_id) = conns.schedule_disconnect("u", "q").await;
        assert!(
            conns
                .claim_expired_disconnect("u", "q", disconnect_id)
                .await
        );
        assert!(
            !conns
                .claim_expired_disconnect("u", "q", disconnect_id)
                .await
        );

        // A newer scheduled disconnect is not claimed by an older one
        let (_rx, old) = conns.schedule_disconnect("u", "r").await;
        let (_rx2, new) = conns.schedule_disconnect("u", "r").await;
        assert!(!conns.claim_expired_disconnect("u", "r", old).await);
        assert!(conns.claim_expired_disconnect("u", "r", new).await);
    }
}
