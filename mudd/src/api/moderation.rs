//! Kicks, bans and password resets: who may do what to whom
//!
//! The HTTP API and the in-game commands share these. Everyone acts only on
//! accounts they outrank, so nobody can move against a peer, a superior or
//! themselves.

use axum::http::StatusCode;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};

use super::AppState;
use super::player_commands::one_line;
use super::universe::{ApiError, api_error, universe_admin};
use super::websocket::ServerMessage;
use crate::auth::accounts::{Account, AuthError, check_new_password};
use crate::auth::bans::{Ban, BanScope};

/// Longest reason kept, in characters
const MAX_REASON_CHARS: usize = 200;

/// Why a moderation request was refused
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("there is no such account")]
    NoSuchAccount,
    #[error("you can only do that to someone with a lower access level")]
    NotOutranked,
    #[error("they are not playing here now")]
    NotHere,
    #[error("they are not banned")]
    NotBanned,
    #[error("{0}")]
    Invalid(String),
    #[error("failed: {0}")]
    Failed(#[from] anyhow::Error),
}

impl From<AuthError> for Refusal {
    fn from(e: AuthError) -> Self {
        Self::Failed(e.into())
    }
}

impl From<Refusal> for ApiError {
    fn from(refusal: Refusal) -> Self {
        let status = match refusal {
            Refusal::NoSuchAccount | Refusal::NotHere | Refusal::NotBanned => StatusCode::NOT_FOUND,
            Refusal::NotOutranked => StatusCode::FORBIDDEN,
            Refusal::Invalid(_) => StatusCode::BAD_REQUEST,
            Refusal::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        api_error(status, refusal.to_string())
    }
}

/// A reason as stored and shown: one line, not too long
fn tidy_reason(reason: &str) -> String {
    one_line(reason).chars().take(MAX_REASON_CHARS).collect()
}

/// `what`, with the reason if one was given
fn with_reason(what: &str, reason: &str) -> String {
    if reason.is_empty() {
        format!("{}.", what)
    } else {
        format!("{}: {}", what, reason)
    }
}

/// What a banned player is told
pub fn ban_message(scope: &BanScope, reason: &str) -> String {
    let what = match scope {
        BanScope::Server => "You are banned from this server",
        BanScope::Universe(_) => "You are banned from this world",
    };
    with_reason(what, reason)
}

/// The account, if `actor` outranks it within `scope`
async fn outranked(
    state: &AppState,
    scope: &BanScope,
    actor: &str,
    target: &str,
) -> Result<Account, Refusal> {
    let Some(account) = state.accounts().get_account(target).await? else {
        return Err(Refusal::NoSuchAccount);
    };
    let higher = match scope {
        BanScope::Universe(id) => state.permissions.outranks(id, actor, target).await,
        BanScope::Server => {
            let actor_level = state.permissions.get_global_level(actor).await;
            actor_level > state.permissions.get_global_level(target).await
        }
    };
    if higher {
        Ok(account)
    } else {
        Err(Refusal::NotOutranked)
    }
}

/// End a player's session in a universe. They may come back.
pub async fn kick(
    state: &AppState,
    universe_id: &str,
    actor: &str,
    target: &str,
    reason: &str,
) -> Result<Account, Refusal> {
    let scope = BanScope::Universe(universe_id.to_string());
    let account = outranked(state, &scope, actor, target).await?;
    let message = with_reason("You were removed from this world", &tidy_reason(reason));
    if !state.connections.kick(&scope, target, &message).await {
        return Err(Refusal::NotHere);
    }
    Ok(account)
}

/// Keep an account out of a universe or the server, ending its sessions
/// there
pub async fn ban(
    state: &AppState,
    scope: &BanScope,
    actor: &str,
    target: &str,
    reason: &str,
) -> Result<Account, Refusal> {
    let account = outranked(state, scope, actor, target).await?;
    let reason = tidy_reason(reason);
    state.bans().add(scope, target, &reason, actor).await?;
    if *scope == BanScope::Server {
        state.devices.revoke_all(&account.username);
    }
    // Once the ban holds: a player connecting meanwhile finds it (see
    // Admission::still_holds)
    crate::db::run::after_commit({
        let (state, scope, target) = (state.clone(), scope.clone(), target.to_string());
        let message = ban_message(&scope, &reason);
        move || async move {
            state.connections.kick(&scope, &target, &message).await;
        }
    })
    .await;
    Ok(account)
}

/// Lift a ban: for those who could have placed it, so that an admin cannot
/// bring back a fellow admin the owner banned
pub async fn unban(
    state: &AppState,
    scope: &BanScope,
    actor: &str,
    target: &str,
) -> Result<Account, Refusal> {
    let account = outranked(state, scope, actor, target).await?;
    if !state.bans().lift(scope, target).await? {
        return Err(Refusal::NotBanned);
    }
    Ok(account)
}

/// Set another account's password (a player who lost theirs), ending
/// everything signed in as it
pub async fn reset_password(
    state: &AppState,
    actor: &str,
    target: &str,
    password: &str,
) -> Result<Account, Refusal> {
    check_new_password(password).map_err(Refusal::Invalid)?;
    let account = outranked(state, &BanScope::Server, actor, target).await?;
    state.accounts().reset_password(target, password).await?;
    state.devices.revoke_all(&account.username);
    let message = "Your password was reset by an admin. Log in again.";
    state
        .connections
        .kick(&BanScope::Server, target, message)
        .await;
    Ok(account)
}

/// kick, ban, unban <player> [reason]: in-game, for admins of the universe
pub async fn command(
    state: &AppState,
    universe_id: &str,
    account_id: &str,
    verb: &str,
    args: &str,
) -> ServerMessage {
    let (name, reason) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    if name.is_empty() {
        let message = format!("Usage: {} <player> [reason]", verb);
        return ServerMessage::Error { message };
    }
    let scope = BanScope::Universe(universe_id.to_string());
    let outcome = async {
        let Some(target) = state.accounts().find_by_name(name).await? else {
            return Err(Refusal::NoSuchAccount);
        };
        match verb {
            "kick" => kick(state, universe_id, account_id, &target.id, reason)
                .await
                .map(|a| format!("You removed {} from this world.", a.username)),
            "ban" => ban(state, &scope, account_id, &target.id, reason)
                .await
                .map(|a| format!("{} is banned from this world.", a.username)),
            _ => unban(state, &scope, account_id, &target.id)
                .await
                .map(|a| format!("{} may come back to this world.", a.username)),
        }
    };
    match outcome.await {
        Ok(text) => ServerMessage::Output { text },
        Err(refusal) => ServerMessage::Error {
            message: format!("{}: {}", name, refusal),
        },
    }
}

/// The universe moderation routes (admins of the universe)
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/universe/{id}/players", get(players))
        .route("/universe/{id}/kick", post(kick_player))
        .route("/universe/{id}/bans", get(bans))
        .route(
            "/universe/{id}/bans/{account}",
            put(ban_player).delete(unban_player),
        )
}

/// Someone playing now
#[derive(Debug, Serialize, sqlx::FromRow)]
struct Player {
    account_id: String,
    username: String,
}

/// GET /universe/{id}/players
async fn players(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
) -> Result<Json<Vec<Player>>, ApiError> {
    let (_, universe) = universe_admin(&state, &headers, &universe_id).await?;
    let mut players = Vec::new();
    for account_id in state.connections.accounts(&universe.id).await {
        let account = state.accounts().get_account(&account_id).await;
        if let Some(account) = account.map_err(Refusal::from)? {
            players.push(Player {
                account_id,
                username: account.username,
            });
        }
    }
    players.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(Json(players))
}

/// Request body for a kick
#[derive(Debug, Deserialize)]
struct KickRequest {
    account_id: String,
    #[serde(default)]
    reason: String,
}

/// Request body for a ban
#[derive(Debug, Deserialize)]
pub struct BanRequest {
    #[serde(default)]
    pub reason: String,
}

/// POST /universe/{id}/kick
async fn kick_player(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
    Json(request): Json<KickRequest>,
) -> Result<StatusCode, ApiError> {
    let (caller, universe) = universe_admin(&state, &headers, &universe_id).await?;
    let target = &request.account_id;
    kick(&state, &universe.id, &caller.id, target, &request.reason).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /universe/{id}/bans
async fn bans(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
) -> Result<Json<Vec<Ban>>, ApiError> {
    let (_, universe) = universe_admin(&state, &headers, &universe_id).await?;
    let bans = state.bans().list(&BanScope::Universe(universe.id)).await;
    Ok(Json(bans.map_err(Refusal::from)?))
}

/// PUT /universe/{id}/bans/{account}
async fn ban_player(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((universe_id, target)): Path<(String, String)>,
    Json(request): Json<BanRequest>,
) -> Result<StatusCode, ApiError> {
    let (caller, universe) = universe_admin(&state, &headers, &universe_id).await?;
    let scope = BanScope::Universe(universe.id);
    ban(&state, &scope, &caller.id, &target, &request.reason).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /universe/{id}/bans/{account}
async fn unban_player(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((universe_id, target)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (caller, universe) = universe_admin(&state, &headers, &universe_id).await?;
    let scope = BanScope::Universe(universe.id);
    unban(&state, &scope, &caller.id, &target).await?;
    Ok(StatusCode::NO_CONTENT)
}
