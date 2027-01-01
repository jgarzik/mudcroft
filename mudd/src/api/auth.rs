//! Authentication API endpoints

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::auth::accounts::{Account, AuthError, Registration, check_new_password};
use crate::auth::bans::BanScope;

/// Build auth router
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth/register", post(register))
        .route("/auth/registration", get(registration))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/auth/password", post(change_password))
        .route("/auth/validate", get(validate))
}

/// Registration request
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
}

/// Authentication response (for register and login)
#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub token: String,
    pub account_id: String,
    pub username: String,
    pub access_level: String,
    /// Proof this device logged in (send it with the next login; it is
    /// renewed each time): spares it the slow queue when the account's name
    /// is under attack. Kept in server memory only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_token: Option<String>,
}

/// Error response
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

/// Register a new account
/// Rules for new accounts: usernames are 3-32 ASCII letters, digits, `_`
/// or `-`; passwords 6 characters (as the web client requires) to 1 KiB
fn validate_credentials(username: &str, password: &str) -> Result<(), String> {
    let len = username.chars().count();
    if !(3..=32).contains(&len) {
        return Err("username must be 3-32 characters".to_string());
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("username may contain only letters, digits, _ and -".to_string());
    }
    check_new_password(password)
}

async fn register(
    State(state): State<AppState>,
    Json(req): Json<RegisterRequest>,
) -> impl IntoResponse {
    if let Err(error) = validate_credentials(&req.username, &req.password) {
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error })).into_response();
    }

    let service = state.accounts();
    match service.registration().await {
        Ok(Registration::Open) => {}
        Ok(Registration::Closed) => {
            let error = "registration is closed on this server".to_string();
            return (StatusCode::FORBIDDEN, Json(ErrorResponse { error })).into_response();
        }
        Err(e) => {
            let error = e.to_string();
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse { error }),
            )
                .into_response();
        }
    }

    match service.create_account(&req.username, &req.password).await {
        Ok((account, token)) => {
            let device_token = remember_device(&state, &account.username, &token).await;
            (
                StatusCode::CREATED,
                Json(AuthResponse {
                    token,
                    account_id: account.id,
                    device_token,
                    username: account.username,
                    access_level: account.access_level,
                }),
            )
                .into_response()
        }
        Err(AuthError::UsernameExists) => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "username already exists".to_string(),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// Whether new accounts can be registered (public: the login page asks)
async fn registration(State(state): State<AppState>) -> impl IntoResponse {
    match state.accounts().registration().await {
        Ok(registration) => {
            Json(serde_json::json!({ "registration": registration })).into_response()
        }
        Err(e) => {
            let error = e.to_string();
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse { error }),
            )
                .into_response()
        }
    }
}

/// Login request
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    /// The device token from this device's last login, if any
    #[serde(default)]
    pub device_token: Option<String>,
}

/// Login with username and password
async fn login(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LoginRequest>,
) -> impl IntoResponse {
    let invalid = || {
        (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: "invalid credentials".to_string(),
            }),
        )
            .into_response()
    };
    // Usernames are at most 32 characters (registration checks): refuse
    // anything long before it reaches a limiter or a hash
    if req.username.len() > 64 {
        return invalid();
    }
    // Failed logins per username and client, checked before any hashing,
    // so nobody can lock another person out by failing under their name.
    // The client is what the receiving node recorded (limit_auth_by_ip).
    let client = headers
        .get(super::ratelimit::CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("internal");
    let username = req.username.to_lowercase();
    let user_key = format!("{}|{}", username, client);
    // A device that logged in to this account before (a valid device token)
    // skips the slow queue below: attackers filling it cannot keep the owner
    // out, and cannot mint such a token by changing address
    let trusted_device = req
        .device_token
        .as_deref()
        .is_some_and(|t| state.devices.verify(&username, t));
    // Reserve before hashing (a burst cannot slip past a check made while
    // others are still hashing); a successful login gives the tokens back
    if let Err(retry) = state.auth_by_user.check(&user_key) {
        return super::ratelimit::too_many(retry);
    }
    if let Err(retry) = state.auth_by_user_cap.check(&username) {
        state.auth_by_user.refund(&user_key);
        return super::ratelimit::too_many(retry);
    }
    // Many failures for this name from many clients: attempts go one at a
    // time, a second apart (about one guess a second however many clients
    // try), rather than being refused, so the owner can still log in; a
    // queue longer than 10 is refused
    let global_ok = state.auth_by_user_global.check(&username).is_ok();
    let _serialized = if global_ok || trusted_device {
        None
    } else {
        let Some(lock) = state.auth_user_locks.get(&username, 10) else {
            state.auth_by_user.refund(&user_key);
            state.auth_by_user_cap.refund(&username);
            return super::ratelimit::too_many(std::time::Duration::from_secs(5));
        };
        let guard = lock.lock_owned().await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        Some(guard)
    };
    let service = state.accounts();

    match service.login(&req.username, &req.password).await {
        Ok((account, token)) => {
            // Only failures count
            state.auth_by_user.refund(&user_key);
            state.auth_by_user_cap.refund(&username);
            if global_ok {
                state.auth_by_user_global.refund(&username);
            }
            // Renew this device's token (a fresh one each login)
            if let Some(ref old) = req.device_token {
                state.devices.revoke(old);
            }
            let device_token = remember_device(&state, &account.username, &token).await;
            (
                StatusCode::OK,
                Json(AuthResponse {
                    token,
                    account_id: account.id,
                    username: account.username,
                    access_level: account.access_level,
                    device_token,
                }),
            )
                .into_response()
        }
        Err(AuthError::Banned { reason }) => {
            let error = super::moderation::ban_message(&BanScope::Server, &reason);
            (StatusCode::FORBIDDEN, Json(ErrorResponse { error })).into_response()
        }
        // The reservation stands as the failure's charge. A device token
        // presented with a wrong password stops being trusted: a stolen one
        // buys at most one unthrottled guess
        Err(AuthError::InvalidCredentials) => {
            if let Some(ref token) = req.device_token {
                state.devices.revoke(token);
            }
            invalid()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// Trust the device of a login that just got `token`, unless a password
/// change or a ban ended that login meanwhile: it revoked the account's
/// device tokens before this one existed
async fn remember_device(state: &AppState, username: &str, token: &str) -> Option<String> {
    let device = state.devices.issue(username)?;
    if let Ok(Some(_)) = state.accounts().validate_token(token).await {
        return Some(device);
    }
    state.devices.revoke(&device);
    None
}

/// Password change request
#[derive(Debug, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Change the caller's own password (bearer token and current password).
/// Ends every other login, device token and open session of the account;
/// the reply carries a new token for this client.
async fn change_password(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ChangePasswordRequest>,
) -> impl IntoResponse {
    let account = match super::universe::authenticate(&headers, &state).await {
        Ok(account) => account,
        Err(e) => return e.into_response(),
    };
    let refuse =
        |status: StatusCode, error: String| (status, Json(ErrorResponse { error })).into_response();
    if let Err(error) = check_new_password(&req.new_password) {
        return refuse(StatusCode::BAD_REQUEST, error);
    }
    // Someone holding a stolen token must not be able to guess the password:
    // wrong ones count like failed logins
    let key = format!("{}|password", account.username.to_lowercase());
    if let Err(retry) = state.auth_by_user.check(&key) {
        return super::ratelimit::too_many(retry);
    }
    let changed = super::finish(change_and_end_logins(state.clone(), account.clone(), req)).await;
    let token = match changed {
        Ok(token) => token,
        Err(AuthError::InvalidCredentials) => {
            return refuse(
                StatusCode::FORBIDDEN,
                "the current password is wrong".to_string(),
            );
        }
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    state.auth_by_user.refund(&key);
    let device_token = remember_device(&state, &account.username, &token).await;
    Json(AuthResponse {
        token,
        device_token,
        account_id: account.id,
        username: account.username,
        access_level: account.access_level,
    })
    .into_response()
}

/// Change the password and end everything signed in with the old one
async fn change_and_end_logins(
    state: AppState,
    account: Account,
    req: ChangePasswordRequest,
) -> Result<String, AuthError> {
    let token = state
        .accounts()
        .change_password(&account.id, &req.current_password, &req.new_password)
        .await?;
    state.devices.revoke_all(&account.username);
    let message = "Your password was changed. Log in again.";
    state
        .connections
        .kick(&BanScope::Server, &account.id, message)
        .await;
    Ok(token)
}

/// Logout request
#[derive(Debug, Deserialize)]
pub struct LogoutRequest {
    pub token: String,
    /// This device's token, revoked with the session
    #[serde(default)]
    pub device_token: Option<String>,
}

/// Logout response
#[derive(Debug, Serialize)]
pub struct LogoutResponse {
    pub success: bool,
}

/// Logout by invalidating token
async fn logout(
    State(state): State<AppState>,
    Json(req): Json<LogoutRequest>,
) -> impl IntoResponse {
    if let Some(ref device) = req.device_token {
        state.devices.revoke(device);
    }
    let service = state.accounts();

    match service.logout(&req.token).await {
        Ok(success) => (StatusCode::OK, Json(LogoutResponse { success })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// Validate query params
#[derive(Debug, Deserialize)]
pub struct ValidateQuery {
    pub token: Option<String>,
}

/// Validate response
#[derive(Debug, Serialize)]
pub struct ValidateResponse {
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_level: Option<String>,
}

/// Validate a token
async fn validate(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<ValidateQuery>,
) -> impl IntoResponse {
    let service = state.accounts();
    // A URL may end up in a proxy's log: the header is the better place
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
    let token = bearer.or(params.token.as_deref()).unwrap_or_default();

    match service.validate_token(token).await {
        Ok(Some(account)) => Json(ValidateResponse {
            valid: true,
            account_id: Some(account.id),
            username: Some(account.username),
            access_level: Some(account.access_level),
        }),
        Ok(None) => Json(ValidateResponse {
            valid: false,
            account_id: None,
            username: None,
            access_level: None,
        }),
        Err(_) => Json(ValidateResponse {
            valid: false,
            account_id: None,
            username: None,
            access_level: None,
        }),
    }
}
