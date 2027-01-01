//! Server administration API (`/admin/*`): global admins and owners only

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};

use super::moderation::{self, BanRequest};
use super::universe::{ApiError, api_error, authenticate, require_admin};
use super::{AppState, finish};
use crate::auth::accounts::{Account, AuthError, Registration};
use crate::auth::bans::BanScope;

/// Build the admin router. Every route requires a global admin.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/admin/settings", get(settings).put(change_settings))
        .route("/admin/accounts", get(accounts))
        .route("/admin/accounts/{id}/password", post(reset_password))
        .route("/admin/accounts/{id}/ban", put(ban).delete(unban))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admins_only,
        ))
}

/// Middleware: refuse anyone but a global admin or owner. Handlers find the
/// caller's account in the request's extensions.
async fn admins_only(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Response {
    let account = match authenticate(&headers, &state).await {
        Ok(account) => account,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = require_admin(&account) {
        return e.into_response();
    }
    request.extensions_mut().insert(account);
    next.run(request).await
}

/// The HTTP answer for a failed account operation
fn auth_error(e: AuthError) -> ApiError {
    let status = match e {
        AuthError::AccountNotFound => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    api_error(status, e.to_string())
}

/// Settings of the whole server
#[derive(Debug, Serialize, Deserialize)]
struct Settings {
    registration: Registration,
}

/// GET /admin/settings
async fn settings(State(state): State<AppState>) -> Result<Json<Settings>, ApiError> {
    let registration = state.accounts().registration().await.map_err(auth_error)?;
    Ok(Json(Settings { registration }))
}

/// PUT /admin/settings
async fn change_settings(
    State(state): State<AppState>,
    Json(new): Json<Settings>,
) -> Result<Json<Settings>, ApiError> {
    state
        .accounts()
        .set_registration(new.registration)
        .await
        .map_err(auth_error)?;
    Ok(Json(new))
}

/// Most accounts in one answer
const PAGE: i64 = 50;

/// Query of GET /admin/accounts
#[derive(Debug, Deserialize)]
struct AccountQuery {
    /// Part of the username, in any case
    #[serde(default)]
    query: String,
    /// How many matches to skip
    #[serde(default)]
    offset: i64,
}

/// An account as admins see it
#[derive(Debug, Serialize, sqlx::FromRow)]
struct AccountRow {
    id: String,
    username: String,
    access_level: String,
    created_at: String,
    /// The reason of a server-wide ban; null if there is none
    banned: Option<String>,
}

/// One page of accounts
#[derive(Debug, Serialize)]
struct AccountPage {
    accounts: Vec<AccountRow>,
    /// Whether more match after these
    more: bool,
}

/// GET /admin/accounts: accounts by name
async fn accounts(
    State(state): State<AppState>,
    Query(q): Query<AccountQuery>,
) -> Result<Json<AccountPage>, ApiError> {
    let mut accounts: Vec<AccountRow> = sqlx::query_as(
        "SELECT a.id, a.username, a.access_level, a.created_at, b.reason AS banned
         FROM accounts a LEFT JOIN bans b ON b.account_id = a.id AND b.universe_id IS NULL
         WHERE instr(lower(a.username), lower(?)) > 0
         ORDER BY a.username COLLATE NOCASE, a.username LIMIT ? OFFSET ?",
    )
    .bind(q.query.trim())
    .bind(PAGE + 1)
    .bind(q.offset.max(0))
    .fetch_all(state.db.pool())
    .await
    .map_err(|e| auth_error(e.into()))?;
    let more = accounts.len() as i64 > PAGE;
    accounts.truncate(PAGE as usize);
    Ok(Json(AccountPage { accounts, more }))
}

/// Request body for a password reset
#[derive(Debug, Deserialize)]
struct ResetRequest {
    new_password: String,
}

/// POST /admin/accounts/{id}/password
async fn reset_password(
    State(state): State<AppState>,
    Extension(caller): Extension<Account>,
    Path(target): Path<String>,
    Json(request): Json<ResetRequest>,
) -> Result<StatusCode, ApiError> {
    finish(async move {
        let password = &request.new_password;
        moderation::reset_password(&state, &caller.id, &target, password).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// PUT /admin/accounts/{id}/ban
async fn ban(
    State(state): State<AppState>,
    Extension(caller): Extension<Account>,
    Path(target): Path<String>,
    Json(request): Json<BanRequest>,
) -> Result<StatusCode, ApiError> {
    finish(async move {
        let scope = BanScope::Server;
        moderation::ban(&state, &scope, &caller.id, &target, &request.reason).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /admin/accounts/{id}/ban
async fn unban(
    State(state): State<AppState>,
    Extension(caller): Extension<Account>,
    Path(target): Path<String>,
) -> Result<StatusCode, ApiError> {
    moderation::unban(&state, &BanScope::Server, &caller.id, &target).await?;
    Ok(StatusCode::NO_CONTENT)
}
