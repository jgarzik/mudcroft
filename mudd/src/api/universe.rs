//! Universe API - Create and manage universes

use std::collections::HashMap;
use std::io::{Cursor, Read};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use super::AppState;
use super::scripting::{self, ScriptContext};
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
    /// Owner account ID
    owner_id: String,
    /// Optional custom config
    #[serde(default)]
    config: serde_json::Value,
    /// Map of lib name to Lua source code (e.g., {"combat": "Combat = {...}", "commands": "Commands = {...}"})
    #[serde(default)]
    libs: HashMap<String, String>,
}

/// Response for universe creation
#[derive(Debug, Serialize)]
struct UniverseCreateResponse {
    id: String,
    name: String,
    libs_loaded: Vec<String>,
}

/// Response for universe list
#[derive(Debug, Serialize)]
struct UniverseListItem {
    id: String,
    name: String,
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
    let room = match state.object_store.get(&universe.id, &request.room_id).await {
        Ok(Some(room)) => room,
        Ok(None) => {
            return api_error(
                StatusCode::NOT_FOUND,
                format!("Room not found: {}", request.room_id),
            )
            .into_response();
        }
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            )
            .into_response();
        }
    };
    if room.class != "room" {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("{} is not a room", request.room_id),
        )
        .into_response();
    }
    if let Err(e) = state.object_store.set_portal(&universe.id, &room.id).await {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to set portal: {}", e),
        )
        .into_response();
    }
    Json(serde_json::json!({ "universe_id": universe.id, "room_id": room.id })).into_response()
}

/// GET /universe/list
/// Returns a list of all available universes (requires authentication)
async fn list_universes(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    // Require authenticated user
    if let Err(e) = authenticate(&headers, &state).await {
        return e.into_response();
    }

    match state.object_store.list_universes().await {
        Ok(universes) => {
            let items: Vec<UniverseListItem> = universes
                .into_iter()
                .map(|(id, name)| UniverseListItem { id, name })
                .collect();
            Json(items).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("Failed to list universes: {}", e),
            }),
        )
            .into_response(),
    }
}

/// POST /universe/create
/// Accepts JSON with universe config and optional Lua libraries (requires admin)
async fn create_universe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<UniverseCreateRequest>,
) -> impl IntoResponse {
    // Require admin access
    let account = match authenticate(&headers, &state).await {
        Ok(acc) => acc,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = require_admin(&account) {
        return e.into_response();
    }

    match process_universe_request(request, &state).await {
        Ok(response) => (StatusCode::CREATED, Json(response)).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: e })).into_response(),
    }
}

/// Process a universe creation request
async fn process_universe_request(
    request: UniverseCreateRequest,
    state: &AppState,
) -> Result<UniverseCreateResponse, String> {
    // Validate and normalize the universe ID
    let universe_id =
        validate_universe_id(&request.id).map_err(|e| format!("Invalid universe ID: {}", e))?;

    // Start with core lib hashes as defaults
    let mut lib_hashes: HashMap<String, String> = state
        .object_store
        .get_core_lib_hashes()
        .await
        .map_err(|e| format!("Failed to get core lib hashes: {}", e))?;

    let mut libs_loaded: Vec<String> = lib_hashes.keys().cloned().collect();
    libs_loaded.sort(); // Deterministic ordering

    // Store request libs and merge (request libs override core libs)
    for (name, source) in &request.libs {
        let hash = state
            .object_store
            .store_code(source)
            .await
            .map_err(|e| format!("Failed to store lib {}: {}", name, e))?;

        // If this is a new lib (not overriding core), add to libs_loaded
        if !lib_hashes.contains_key(name) {
            libs_loaded.push(name.clone());
        }

        lib_hashes.insert(name.clone(), hash);
    }

    // Build final config with lib hashes
    let mut final_config = request.config.clone();
    if let Some(obj) = final_config.as_object_mut() {
        obj.insert("lib_hashes".to_string(), serde_json::json!(lib_hashes));
    } else {
        final_config = serde_json::json!({
            "lib_hashes": lib_hashes
        });
    }

    // Create universe in database
    state
        .object_store
        .create_universe(&universe_id, &request.name, &request.owner_id, final_config)
        .await
        .map_err(|e| format!("Failed to create universe: {}", e))?;

    Ok(UniverseCreateResponse {
        id: universe_id,
        name: request.name,
        libs_loaded,
    })
}

/// POST /universe/upload
/// Accepts ZIP file with universe.json and Lua libraries (requires admin)
async fn upload_universe(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    // Require admin access
    let account = match authenticate(&headers, &state).await {
        Ok(acc) => acc,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = require_admin(&account) {
        return e.into_response();
    }

    match create_universe_from_zip(&body, &state).await {
        Ok(response) => (StatusCode::CREATED, Json(response)).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: e })).into_response(),
    }
}

/// Create universe from ZIP file
async fn create_universe_from_zip(
    zip_data: &[u8],
    state: &AppState,
) -> Result<UniverseCreateResponse, String> {
    /// Universe config parsed from universe.json in zipfile
    #[derive(Debug, Deserialize)]
    struct ZipUniverseConfig {
        /// Universe ID (required, DNS-subdomain style)
        id: String,
        name: String,
        owner_id: String,
        #[serde(default)]
        config: serde_json::Value,
    }

    // Extract all data from ZIP synchronously (ZipArchive is not Send)
    let (universe_config, lua_files): (ZipUniverseConfig, Vec<(String, String)>) = {
        let cursor = Cursor::new(zip_data);
        let mut archive =
            ZipArchive::new(cursor).map_err(|e| format!("Invalid ZIP file: {}", e))?;

        // Read universe.json
        let config: ZipUniverseConfig = {
            let mut file = archive
                .by_name("universe.json")
                .map_err(|_| "Missing universe.json in ZIP file".to_string())?;

            let mut contents = String::new();
            file.read_to_string(&mut contents)
                .map_err(|e| format!("Failed to read universe.json: {}", e))?;

            serde_json::from_str(&contents).map_err(|e| format!("Invalid universe.json: {}", e))?
        };

        // Get all Lua file names
        let file_names: Vec<String> = (0..archive.len())
            .filter_map(|i| {
                let file = archive.by_index(i).ok()?;
                // Skip entries whose names cannot be decoded
                file.name().ok().map(|name| name.to_string())
            })
            .collect();

        // Extract all Lua files
        let mut lua_files = Vec::new();
        for name in file_names {
            if name.ends_with(".lua") {
                let mut file = archive
                    .by_name(&name)
                    .map_err(|e| format!("Failed to read {}: {}", name, e))?;

                let mut source = String::new();
                file.read_to_string(&mut source)
                    .map_err(|e| format!("Failed to read {}: {}", name, e))?;

                // Clean name (remove lib/ prefix and .lua suffix)
                let clean_name = name
                    .strip_prefix("lib/")
                    .unwrap_or(&name)
                    .strip_suffix(".lua")
                    .unwrap_or(&name)
                    .to_string();

                lua_files.push((clean_name, source));
            }
        }

        (config, lua_files)
    };
    // ZipArchive is now dropped, safe to do async operations

    // Validate and normalize the universe ID
    let universe_id = validate_universe_id(&universe_config.id)
        .map_err(|e| format!("Invalid universe ID: {}", e))?;

    // Start with core lib hashes as defaults
    let mut lib_hashes: HashMap<String, String> = state
        .object_store
        .get_core_lib_hashes()
        .await
        .map_err(|e| format!("Failed to get core lib hashes: {}", e))?;

    let mut libs_loaded: Vec<String> = lib_hashes.keys().cloned().collect();
    libs_loaded.sort(); // Deterministic ordering

    // Store ZIP Lua files and merge (ZIP libs override core libs)
    for (name, source) in lua_files {
        let hash = state
            .object_store
            .store_code(&source)
            .await
            .map_err(|e| format!("Failed to store {}: {}", name, e))?;

        // If this is a new lib (not overriding core), add to libs_loaded
        if !lib_hashes.contains_key(&name) {
            libs_loaded.push(name.clone());
        }

        lib_hashes.insert(name, hash);
    }

    // Build final config with lib hashes
    let mut final_config = universe_config.config.clone();
    if let Some(obj) = final_config.as_object_mut() {
        obj.insert("lib_hashes".to_string(), serde_json::json!(lib_hashes));
    } else {
        final_config = serde_json::json!({
            "lib_hashes": lib_hashes
        });
    }

    // Create universe in database
    state
        .object_store
        .create_universe(
            &universe_id,
            &universe_config.name,
            &universe_config.owner_id,
            final_config,
        )
        .await
        .map_err(|e| format!("Failed to create universe: {}", e))?;

    Ok(UniverseCreateResponse {
        id: universe_id,
        name: universe_config.name,
        libs_loaded,
    })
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

    // Security: only allow scripts from the scripts/ directory, no path traversal
    let script_name = &request.script;
    if script_name.contains("..") || script_name.starts_with('/') {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Invalid script path".to_string(),
            }),
        )
            .into_response();
    }

    // Read script file
    let script_path = format!("scripts/{}", script_name);
    let script_content = match std::fs::read_to_string(&script_path) {
        Ok(content) => content,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("Script not found: {} ({})", script_name, e),
                }),
            )
                .into_response();
        }
    };

    // Run the script (universe libs loaded, script messages delivered)
    let ctx = ScriptContext {
        universe_id: universe_id.clone(),
        user_id: Some(run_as),
        room_id: None,
        object_id: None,
        // The caller pays, even when running as an account it outranks
        payer: Some(account.id.clone()),
    };
    let result = scripting::run_lua(
        &state,
        &ctx,
        &script_content,
        Vec::new(),
        scripting::eval_config(),
    )
    .await;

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
