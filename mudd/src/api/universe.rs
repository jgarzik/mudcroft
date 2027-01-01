//! Universe API - Create and manage universes

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::IntoResponse,
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use tracing::info;
use zip::ZipArchive;

use super::scripting::{self, ScriptContext};
use super::{AppState, finish};
use crate::auth::accounts::Account;
use crate::auth::bans::BanScope;
use crate::permissions::AccessLevel;
use crate::universe::validate_universe_id;

/// Extract and validate bearer token from Authorization header
pub(super) async fn authenticate(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<Account, (StatusCode, Json<ErrorResponse>)> {
    let auth_header = headers
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse {
                    error: "Missing Authorization header".to_string(),
                }),
            )
        })?;

    let token = auth_header.strip_prefix("Bearer ").ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: "Invalid Authorization header format (expected 'Bearer <token>')"
                    .to_string(),
            }),
        )
    })?;

    let service = state.accounts();
    service
        .validate_token(token)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse {
                    error: "Invalid or expired token".to_string(),
                }),
            )
        })
}

/// Check if account has admin access
pub(super) fn require_admin(account: &Account) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    let level: AccessLevel = account.access_level.parse().unwrap_or_default();
    if !level.can_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "Admin access required".to_string(),
            }),
        ));
    }
    Ok(())
}

/// Universe creation request - JSON with libs as code strings
#[derive(Debug, Deserialize)]
struct UniverseCreateRequest {
    /// Universe ID (required, DNS-subdomain style: 3-64 chars, lowercase alphanumeric and hyphens)
    id: String,
    /// Universe name
    name: String,
    /// Owner account ID; the caller if left out
    owner_id: Option<String>,
    /// Optional custom config
    #[serde(default)]
    config: serde_json::Value,
    /// Map of lib name to Lua source code (e.g., {"combat": "Combat = {...}", "commands": "Commands = {...}"})
    #[serde(default)]
    libs: HashMap<String, String>,
    /// A script from the scripts/ directory that builds the world
    script: Option<String>,
    /// The room players spawn in
    portal: Option<String>,
}

/// Response for universe creation
#[derive(Debug, Serialize)]
struct UniverseCreateResponse {
    id: String,
    name: String,
    libs_loaded: Vec<String>,
    /// What the script returned, if one ran
    #[serde(skip_serializing_if = "Option::is_none")]
    script_result: Option<String>,
}

/// Response for universe list
#[derive(Debug, Serialize)]
struct UniverseListItem {
    id: String,
    name: String,
    /// The caller's level there
    access_level: String,
}

/// Error response
#[derive(Debug, Serialize)]
pub(super) struct ErrorResponse {
    error: String,
}

/// Request to run a script file
#[derive(Debug, Deserialize)]
struct RunScriptRequest {
    /// Script filename (relative to scripts/ directory)
    script: String,
    /// Optional account ID for permission context
    account_id: Option<String>,
}

/// Response from running a script
#[derive(Debug, Serialize)]
struct RunScriptResponse {
    result: String,
}

/// Build the universe router
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/universe/list", get(list_universes))
        .route("/universe/create", post(create_universe))
        .route("/universe/upload", post(upload_universe))
        .route("/universe/{id}", delete(delete_universe))
        .route("/universe/{id}/run_script", post(run_script))
        .route("/universe/{id}/portal", post(set_portal))
}

pub(super) type ApiError = (StatusCode, Json<ErrorResponse>);

pub(super) fn api_error(status: StatusCode, error: impl Into<String>) -> ApiError {
    (
        status,
        Json(ErrorResponse {
            error: error.into(),
        }),
    )
}

/// Authenticate the caller and require admin+ in universe `universe_id`
/// (a global admin, a member admin, or the universe's owner). Returns the
/// caller and the universe (its id normalized).
pub(super) async fn universe_admin(
    state: &AppState,
    headers: &HeaderMap,
    universe_id: &str,
) -> Result<(Account, crate::objects::UniverseInfo), ApiError> {
    let account = authenticate(headers, state).await?;
    // Normalize like create and /ws (ids are case-insensitive)
    let universe_id = validate_universe_id(universe_id).map_err(|e| {
        api_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid universe ID: {}", e),
        )
    })?;
    let universe = match state.object_store.get_universe(&universe_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                format!("Universe not found: {}", universe_id),
            ));
        }
        Err(e) => {
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            ));
        }
    };
    let level = state
        .permissions
        .get_access_level(&universe.id, &account.id)
        .await;
    if !level.can_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Admin access or universe ownership required",
        ));
    }
    // An admin of the universe its owner banned is out, here as in the game
    let scope = BanScope::Universe(universe.id.clone());
    match state.bans().reason(&scope, &account.id).await {
        Ok(None) => Ok((account, universe)),
        Ok(Some(reason)) => Err(api_error(
            StatusCode::FORBIDDEN,
            super::moderation::ban_message(&scope, &reason),
        )),
        Err(e) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Database error: {}", e),
        )),
    }
}

/// Request body for POST /universe/{id}/portal
#[derive(Debug, Deserialize)]
struct SetPortalRequest {
    /// Room players spawn in (an object of class `room` in the universe)
    room_id: String,
}

/// POST /universe/{id}/portal: set the room new players spawn in.
/// Universe admin+.
async fn set_portal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
    Json(request): Json<SetPortalRequest>,
) -> impl IntoResponse {
    let (_account, universe) = match universe_admin(&state, &headers, &universe_id).await {
        Ok(ok) => ok,
        Err(e) => return e.into_response(),
    };
    match place_portal(&state, &universe.id, &request.room_id).await {
        Ok(room_id) => Json(serde_json::json!({ "universe_id": universe.id, "room_id": room_id }))
            .into_response(),
        Err((status, error)) => api_error(status, error).into_response(),
    }
}

/// Make a room the universe's portal; returns its id
async fn place_portal(
    state: &AppState,
    universe_id: &str,
    room_id: &str,
) -> Result<String, (StatusCode, String)> {
    let failed = |e| {
        let error = format!("Database error: {e}");
        (StatusCode::INTERNAL_SERVER_ERROR, error)
    };
    let room = state.object_store.get(universe_id, room_id).await;
    let Some(room) = room.map_err(failed)? else {
        return Err((StatusCode::NOT_FOUND, format!("Room not found: {room_id}")));
    };
    if room.class != "room" {
        let error = format!("{room_id} is not a room");
        return Err((StatusCode::BAD_REQUEST, error));
    }
    let set = state.object_store.set_portal(universe_id, &room.id).await;
    set.map_err(failed)?;
    Ok(room.id)
}

/// GET /universe/list
/// Returns a list of all available universes (requires authentication)
async fn list_universes(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<UniverseListItem>>, ApiError> {
    let account = authenticate(&headers, &state).await?;
    let universes = state.object_store.list_universes().await.map_err(|e| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to list universes: {}", e),
        )
    })?;
    let mut items = Vec::new();
    for (id, name) in universes {
        let level = state.permissions.get_access_level(&id, &account.id).await;
        items.push(UniverseListItem {
            id,
            name,
            access_level: level.as_str().to_string(),
        });
    }
    Ok(Json(items))
}

/// POST /universe/create
/// Accepts JSON with universe config and optional Lua libraries (requires admin)
async fn create_universe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<UniverseCreateRequest>,
) -> Result<(StatusCode, Json<UniverseCreateResponse>), ApiError> {
    let account = authenticate(&headers, &state).await?;
    require_admin(&account)?;
    create_from_request(state, account, request).await
}

/// POST /universe/upload
/// Accepts ZIP file with universe.json and Lua libraries (requires admin)
async fn upload_universe(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<UniverseCreateResponse>), ApiError> {
    let account = authenticate(&headers, &state).await?;
    require_admin(&account)?;
    let request = request_from_zip(&body).map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    create_from_request(state, account, request).await
}

/// Create the universe as one change: if its script or portal fails, there
/// is no universe
async fn create_from_request(
    state: AppState,
    account: Account,
    request: UniverseCreateRequest,
) -> Result<(StatusCode, Json<UniverseCreateResponse>), ApiError> {
    let created = finish(async move {
        scripting::in_run(&state, build_universe(&state, &account, request)).await
    });
    match created.await {
        Ok(response) => Ok((StatusCode::CREATED, Json(response))),
        Err(e) => Err(api_error(StatusCode::BAD_REQUEST, e)),
    }
}

/// Names of routes under /universe: a world called so would be out of reach
/// of `/universe/{id}`
const ROUTE_NAMES: [&str; 3] = ["list", "create", "upload"];

/// Create the universe and, if asked to, run its script and set its portal
async fn build_universe(
    state: &AppState,
    account: &Account,
    request: UniverseCreateRequest,
) -> Result<UniverseCreateResponse, String> {
    // Validate and normalize the universe ID
    let id = validate_universe_id(&request.id).map_err(|e| format!("Invalid universe ID: {e}"))?;
    if ROUTE_NAMES.contains(&id.as_str()) {
        return Err(format!("Invalid universe ID: \"{id}\" is reserved"));
    }
    let (lib_hashes, libs_loaded) = store_libs(state, request.libs).await?;

    let mut config = request.config;
    if !config.is_object() {
        config = serde_json::json!({});
    }
    config["lib_hashes"] = serde_json::json!(lib_hashes);

    let owner = request.owner_id.as_deref().unwrap_or(&account.id);
    state
        .object_store
        .create_universe(&id, &request.name, owner, config)
        .await
        .map_err(|e| format!("Failed to create universe: {e}"))?;

    let script_result = match request.script {
        Some(ref script) => {
            let source = read_script(script).map_err(|(_, e)| e)?;
            let ran = run_source(state, &id, account, account.id.clone(), &source).await;
            Some(ran.map_err(|e| format!("Script error: {e}"))?)
        }
        None => None,
    };
    if let Some(ref room) = request.portal {
        place_portal(state, &id, room).await.map_err(|(_, e)| e)?;
    }
    Ok(UniverseCreateResponse {
        id,
        name: request.name,
        libs_loaded,
        script_result,
    })
}

/// Store a new universe's own libraries over the core ones: the content
/// hash of each, and the names in order
async fn store_libs(
    state: &AppState,
    libs: HashMap<String, String>,
) -> Result<(BTreeMap<String, String>, Vec<String>), String> {
    let core = state
        .object_store
        .get_core_lib_hashes()
        .await
        .map_err(|e| format!("Failed to get core lib hashes: {e}"))?;
    let mut hashes: BTreeMap<String, String> = core.into_iter().collect();
    for (name, source) in libs {
        let hash = state
            .object_store
            .store_code(&source)
            .await
            .map_err(|e| format!("Failed to store lib {name}: {e}"))?;
        hashes.insert(name, hash);
    }
    let names = hashes.keys().cloned().collect();
    Ok((hashes, names))
}

/// Read a ZIP file's universe.json, and its .lua files as libraries
fn request_from_zip(zip_data: &[u8]) -> Result<UniverseCreateRequest, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(zip_data)).map_err(|e| format!("Invalid ZIP file: {e}"))?;

    let mut contents = String::new();
    archive
        .by_name("universe.json")
        .map_err(|_| "Missing universe.json in ZIP file".to_string())?
        .read_to_string(&mut contents)
        .map_err(|e| format!("Failed to read universe.json: {e}"))?;
    let mut request: UniverseCreateRequest =
        serde_json::from_str(&contents).map_err(|e| format!("Invalid universe.json: {e}"))?;

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read the ZIP file: {e}"))?;
        // Entries whose names cannot be decoded are skipped
        let Some(name) = file.name().ok().map(|name| name.to_string()) else {
            continue;
        };
        let Some(lib) = name.strip_suffix(".lua") else {
            continue;
        };
        let mut source = String::new();
        file.read_to_string(&mut source)
            .map_err(|e| format!("Failed to read {name}: {e}"))?;
        let lib = lib.strip_prefix("lib/").unwrap_or(lib).to_string();
        request.libs.insert(lib, source);
    }
    Ok(request)
}

/// Request body for DELETE /universe/{id}
#[derive(Debug, Deserialize)]
struct DeleteUniverseRequest {
    /// The universe's id again, so that nothing is deleted by a slip
    id: String,
}

/// DELETE /universe/{id}: for its owner and global admins
async fn delete_universe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
    Json(request): Json<DeleteUniverseRequest>,
) -> Result<StatusCode, ApiError> {
    let (account, universe) = universe_admin(&state, &headers, &universe_id).await?;
    if universe.owner_id != account.id && require_admin(&account).is_err() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Only its owner or a server admin can delete a universe",
        ));
    }
    if request.id != universe.id {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("To delete it, send its id: {{\"id\": \"{}\"}}", universe.id),
        ));
    }
    info!("{} deletes universe {}", account.username, universe.id);
    finish(async move { erase_universe(&state, universe.id).await })
        .await
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete a universe and everything in it as one change; its players are
/// told and their sessions end
async fn erase_universe(state: &AppState, id: String) -> Result<(), String> {
    scripting::in_run(state, async {
        let deleted = state.object_store.delete_universe(&id).await;
        deleted.map_err(|e| format!("Failed to delete universe: {e}"))?;
        let state = state.clone();
        crate::db::run::after_commit(move || async move {
            if let Err(e) = super::primary::rebuild_caches(&state).await {
                tracing::error!("rebuilding caches after deleting {}: {}", id, e);
            }
            let message = "This world was deleted.";
            state.connections.kick_everyone(&id, message).await;
        })
        .await;
        Ok(())
    })
    .await
}

/// POST /universe/:id/run_script
/// Run a Lua script file from the scripts/ directory in the context of a universe
/// Requires admin access OR universe ownership
async fn run_script(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(universe_id): Path<String>,
    Json(request): Json<RunScriptRequest>,
) -> impl IntoResponse {
    let (account, universe) = match universe_admin(&state, &headers, &universe_id).await {
        Ok(ok) => ok,
        Err(e) => return e.into_response(),
    };
    let universe_id = universe.id.clone();

    // Run as the authenticated caller. An admin+ may run as another account,
    // but only one it outranks (no impersonating peers or superiors, and a
    // universe owner never runs as a global admin).
    let run_as = match request.account_id {
        Some(other) if other != account.id => {
            if !state
                .permissions
                .outranks(&universe.id, &account.id, &other)
                .await
            {
                return (
                    StatusCode::FORBIDDEN,
                    Json(ErrorResponse {
                        error: "Cannot run a script as that account".to_string(),
                    }),
                )
                    .into_response();
            }
            other
        }
        _ => account.id.clone(),
    };

    let source = match read_script(&request.script) {
        Ok(source) => source,
        Err((status, error)) => return api_error(status, error).into_response(),
    };
    let result = run_source(&state, &universe_id, &account, run_as, &source).await;

    match result {
        Ok(output) => (StatusCode::OK, Json(RunScriptResponse { result: output })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!("Script error: {}", e),
            }),
        )
            .into_response(),
    }
}

/// A Lua script from the scripts/ directory, and nowhere else
fn read_script(name: &str) -> Result<String, (StatusCode, String)> {
    if name.contains("..") || name.starts_with('/') {
        return Err((StatusCode::BAD_REQUEST, "Invalid script path".to_string()));
    }
    std::fs::read_to_string(format!("scripts/{name}")).map_err(|e| {
        let error = format!("Script not found: {name} ({e})");
        (StatusCode::NOT_FOUND, error)
    })
}

/// Run a script in a universe as `run_as` (universe libs loaded, script
/// messages delivered)
async fn run_source(
    state: &AppState,
    universe_id: &str,
    caller: &Account,
    run_as: String,
    source: &str,
) -> Result<String, String> {
    let ctx = ScriptContext {
        universe_id: universe_id.to_string(),
        user_id: Some(run_as),
        room_id: None,
        object_id: None,
        // The caller pays, even when running as an account it outranks
        payer: Some(caller.id.clone()),
    };
    scripting::run_lua(state, &ctx, source, Vec::new(), scripting::eval_config()).await
}
