//! Image serving endpoint
//!
//! GET /images/{hash} - Serve image by content hash

use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

use super::AppState;

/// Build the images router
pub fn router() -> Router<AppState> {
    Router::new().route("/{hash}", get(get_image))
}

/// An image never changes, as its name is its hash
const FOREVER: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");

/// Serve an image by hash
async fn get_image(Path(hash): Path<String>, State(state): State<AppState>) -> Response {
    let mut response = match state.image_store.get(&hash).await {
        Ok(Some(image)) => ([(header::CONTENT_TYPE, image.mime_type)], image.data).into_response(),
        Ok(None) => match from_primary(&state, &hash).await {
            Some(response) => response,
            None => return (StatusCode::NOT_FOUND, "Image not found").into_response(),
        },
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("Error: {}", e)).into_response();
        }
    };
    let keep = match response.status() {
        StatusCode::OK => FOREVER,
        _ => HeaderValue::from_static("no-store"),
    };
    response.headers_mut().insert(header::CACHE_CONTROL, keep);
    response
}

/// Ask the primary, if this could be the name of an image
async fn from_primary(state: &AppState, hash: &str) -> Option<Response> {
    let is_hash = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if !is_hash {
        return None;
    }
    super::gateway::image_from_primary(state, hash).await
}
