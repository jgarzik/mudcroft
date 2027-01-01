//! Server administration API (`/admin/*`): global admins and owners only

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};

use super::AppState;
use super::universe::{ApiError, api_error, authenticate, require_admin};
use crate::auth::accounts::{AuthError, Registration};

/// Build the admin router. Every route requires a global admin.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/admin/settings", get(settings).put(change_settings))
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
