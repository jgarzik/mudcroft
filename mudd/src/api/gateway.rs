//! Gateways (docs/cluster-design.md, Gateways)
//!
//! A cluster node that is not the primary still accepts players and API
//! calls, but runs nothing itself:
//! - `/auth/*`, `/admin/*` and `/universe/*` requests are forwarded to the primary over
//!   the cluster port and answered with its response;
//! - a game connection is relayed to a session on the primary (one cluster
//!   connection per player). If that connection drops without the primary
//!   ending the session, the primary has failed over: the player is told,
//!   and the gateway reopens the session on the new primary. Each command
//!   is sent with an id (the client's, or one the gateway assigns); the
//!   primary answers `done` once it has finished (saved or refused).
//!   Commands still unanswered when the primary is lost are sent again, in
//!   order and with the same ids, to the new primary, which does not run a
//!   command whose id it has already saved: exactly once.
//!
//! The primary serves forwarded requests with its own router, and
//! forwarded sessions exactly like local ones.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use openraft::async_runtime::WatchReceiver;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use super::AppState;
use super::liveness::Liveness;
use super::websocket::{SEND_TIMEOUT, ServerMessage, WsParams};
use crate::raft::transport::{
    self, GameFrame, GameHook, GameOpen, HttpHook, HttpRequest, HttpResponse, PeerClient,
};

/// Marks a request a gateway forwarded: a node that receives one and is not
/// the primary either answers 503 instead of forwarding it again
const FORWARDED: &str = "x-mudd-forwarded";

/// Largest forwarded request body (a universe upload)
const MAX_BODY: usize = 64 * 1024 * 1024;

/// How long a gateway waits for a primary (an election) before giving up
const PRIMARY_WAIT: Duration = Duration::from_secs(30);

/// Headers that travel with a forwarded request or response
const PASSED_HEADERS: [&str; 3] = [
    "authorization",
    "content-type",
    // The client as the gateway saw it (login rate limits)
    super::ratelimit::CLIENT_HEADER,
];

/// The primary's cluster address (this node's own if it is the primary)
pub(super) fn primary_addr(state: &AppState) -> Option<String> {
    let metrics = state.raft_writer.raft().server_metrics();
    let metrics = metrics.borrow_watched();
    let leader = metrics.current_leader?;
    // A node that stepped down can still name itself as leader
    if leader == metrics.id && !state.raft_writer.is_leader() {
        return None;
    }
    let members = metrics.membership_config.membership();
    let addr = members.get_node(&leader)?.addr.clone();
    (!addr.is_empty()).then_some(addr)
}

/// Resolves once the primary is a node at another address than `addr`. A
/// connection does not tell: to a host that hangs or lost its power it stays
/// open.
async fn primary_moved(state: &AppState, addr: &str) {
    let mut metrics = state.raft_writer.raft().server_metrics();
    // (this node counts as the primary only once a majority confirms it)
    let mut own_term = state.primary.clone();
    while primary_addr(state).is_none_or(|now| now == addr) {
        let over = tokio::select! {
            changed = metrics.changed() => changed.is_err(),
            changed = own_term.changed() => changed.is_err(),
        };
        if over {
            return;
        }
    }
}

/// An image that this node does not have: the news of it can arrive before
/// it does. The primary has it, or nobody; 503 if it cannot be asked now.
pub(super) async fn image_from_primary(state: &AppState, hash: &str) -> Option<Response> {
    let (_, security) = state.raft_writer.cluster()?;
    if state.raft_writer.is_leader() {
        return None;
    }
    let request = HttpRequest {
        method: "GET".to_string(),
        uri: format!("/images/{hash}"),
        headers: Vec::new(),
        body: String::new(),
    };
    // (anybody may ask, for anything)
    static LOOKUPS: Semaphore = Semaphore::const_new(4);
    let answer = async {
        let _turn = LOOKUPS.acquire().await.ok()?;
        let primary = PeerClient::new(primary_addr(state)?, security.clone());
        // (one that hangs must not keep the turn from the next primary)
        let answer = tokio::time::timeout(Duration::from_secs(5), primary.http(&request));
        answer.await.ok()?.ok()
    };
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
    match answer.ok().flatten() {
        Some(response) if response.status == StatusCode::NOT_FOUND.as_u16() => None,
        Some(response) if response.status == StatusCode::OK.as_u16() => {
            Some(into_response(response))
        }
        _ => Some(plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the image cannot be fetched now; try again",
        )),
    }
}

fn plain(status: StatusCode, text: &str) -> Response {
    (status, text.to_string()).into_response()
}

/// Middleware on the API routes: run locally on the primary, forward
/// elsewhere
pub async fn forward_to_primary(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some((_, security)) = state.raft_writer.cluster() else {
        return next.run(request).await;
    };
    if state.primary_active()
        || (state.raft_writer.is_leader()
            && state.wait_primary_active(Duration::from_secs(5)).await)
    {
        return next.run(request).await;
    }
    if state.raft_writer.is_leader() {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the primary is starting; try again",
        );
    }
    if request.headers().contains_key(FORWARDED) {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "not the primary; try again",
        );
    }
    let Some(addr) = primary_addr(&state) else {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "no primary right now; try again",
        );
    };
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(body) => body,
        Err(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    let forwarded = HttpRequest {
        method: parts.method.to_string(),
        uri: parts
            .uri
            .path_and_query()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "/".to_string()),
        headers: PASSED_HEADERS
            .iter()
            .filter_map(|name| {
                parts
                    .headers
                    .get(*name)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| (name.to_string(), v.to_string()))
            })
            .collect(),
        body: BASE64.encode(&body),
    };
    match PeerClient::new(addr, security.clone())
        .http(&forwarded)
        .await
    {
        Ok(response) => into_response(response),
        Err(e) => {
            // The path only: a query string can carry a token
            warn!(
                "gateway: forwarding {} {} failed: {}",
                parts.method,
                parts.uri.path(),
                e
            );
            plain(
                StatusCode::BAD_GATEWAY,
                "the primary did not answer; try again",
            )
        }
    }
}

fn into_response(forwarded: HttpResponse) -> Response {
    let status = StatusCode::from_u16(forwarded.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = BASE64.decode(forwarded.body).unwrap_or_default();
    let mut response = (status, body).into_response();
    for (name, value) in forwarded.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// The headers of the primary's response that the client gets (the gateway
/// adds its own security headers)
fn returned_headers(headers: &axum::http::HeaderMap) -> Vec<(String, String)> {
    ["content-type", "retry-after"]
        .into_iter()
        .filter_map(|name| {
            let value = headers.get(name)?.to_str().ok()?;
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

/// On the primary: serve a forwarded request with the node's own router
async fn serve_forwarded(app: Router, forwarded: HttpRequest) -> HttpResponse {
    use tower::ServiceExt;
    let failed = |status: StatusCode| HttpResponse {
        status: status.as_u16(),
        headers: Vec::new(),
        body: String::new(),
    };
    let Ok(body) = BASE64.decode(&forwarded.body) else {
        return failed(StatusCode::BAD_REQUEST);
    };
    let mut builder = axum::http::Request::builder()
        .method(forwarded.method.as_str())
        .uri(forwarded.uri.as_str())
        .header(FORWARDED, "1");
    for (name, value) in &forwarded.headers {
        if PASSED_HEADERS.contains(&name.as_str()) {
            builder = builder.header(name.as_str(), value.as_str());
        }
    }
    let Ok(request) = builder.body(axum::body::Body::from(body)) else {
        return failed(StatusCode::BAD_REQUEST);
    };
    let response = match app.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status().as_u16();
    let headers = returned_headers(response.headers());
    match axum::body::to_bytes(response.into_body(), MAX_BODY).await {
        Ok(body) => HttpResponse {
            status,
            headers,
            body: BASE64.encode(&body),
        },
        Err(_) => failed(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Install the handlers the cluster port uses to serve forwarded requests
/// and sessions (when this node is, or becomes, the primary)
pub fn install_hooks(state: &AppState, app: &Router) {
    let Some((service, _)) = state.raft_writer.cluster() else {
        return;
    };
    let app = app.clone();
    let http: HttpHook = Arc::new(move |request| {
        let app = app.clone();
        Box::pin(serve_forwarded(app, request))
    });
    let session_state = state.clone();
    let game: GameHook = Arc::new(move |open, stream| {
        let state = session_state.clone();
        Box::pin(super::websocket::serve_remote_session(state, open, stream))
    });
    let level_state = state.clone();
    let level: crate::raft::transport::LevelHook = Arc::new(move |request| {
        let state = level_state.clone();
        Box::pin(async move {
            let level: crate::admin::GlobalLevel = request.level.parse()?;
            crate::admin::apply_global_level(
                &state.accounts(),
                state.db.pool(),
                &request.username,
                level,
            )
            .await
            .map_err(|e| e.to_string())?;
            // Cached levels are rebuilt from the table
            state.permissions.reset().await.map_err(|e| e.to_string())
        })
    });
    service.set_hooks(http, game, level);
}

/// `/ws` on a gateway: check the token with the primary (this node's copy
/// may not have a just-registered account yet), then relay
pub async fn ws_upgrade(ws: WebSocketUpgrade, params: WsParams, state: AppState) -> Response {
    let (Some(universe), Some(token)) = (params.universe, params.token) else {
        return plain(
            StatusCode::BAD_REQUEST,
            "Universe and token required: ?universe=<id>&token=<token>",
        );
    };
    let universe = match crate::universe::validate_universe_id(&universe) {
        Ok(id) => id,
        Err(e) => {
            return plain(
                StatusCode::BAD_REQUEST,
                &format!("Invalid universe ID: {}", e),
            );
        }
    };
    let Some((_, security)) = state.raft_writer.cluster().cloned() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "not a cluster member");
    };
    let Some(addr) = primary_addr(&state) else {
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "no primary right now; try again",
        );
    };
    let check = HttpRequest {
        method: "GET".to_string(),
        uri: format!("/auth/validate?token={}", urlencoding_minimal(&token)),
        headers: Vec::new(),
        body: String::new(),
    };
    // /auth/validate answers 200 either way: the body says whether it is
    match PeerClient::new(addr, security).http(&check).await {
        Ok(response) if response.status == 200 && token_valid(&response) => {}
        Ok(_) => {
            return plain(
                StatusCode::UNAUTHORIZED,
                "A valid token is required: ?token=<token>",
            );
        }
        Err(_) => {
            return plain(
                StatusCode::BAD_GATEWAY,
                "the primary did not answer; try again",
            );
        }
    }
    let open = GameOpen { universe, token };
    ws.on_upgrade(move |socket| relay(socket, state, open))
}

fn token_valid(response: &HttpResponse) -> bool {
    BASE64
        .decode(&response.body)
        .ok()
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
        .and_then(|v| v["valid"].as_bool())
        .unwrap_or(false)
}

/// Percent-encode a token for a query string (tokens are hex; anything else
/// is encoded byte by byte)
fn urlencoding_minimal(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

enum Outcome {
    /// The player left
    ClientGone,
    /// The primary ended the session on purpose
    Ended,
    /// The connection to the primary dropped: a failover
    Lost,
    /// The node was not (yet) the primary, or dropped the connection before
    /// any message: try again quietly
    NotReady,
}

/// The command sent to the primary and not yet answered `done`
struct InFlight {
    id: String,
    /// The JSON sent (resent as is after a failover)
    json: String,
    /// The gateway assigned the id: its `done` is not the client's business
    ours: bool,
}

/// A client message to forward: a command gets an id if it has none
/// (returned as the command now in flight)
fn tag_command(text: &str) -> (String, Option<InFlight>) {
    let Ok(mut msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return (text.to_string(), None);
    };
    if msg["type"] != "command" {
        return (text.to_string(), None);
    }
    let (id, ours) = match msg["id"].as_str() {
        Some(id) if !id.is_empty() && id.len() <= 64 => (id.to_string(), false),
        _ => (format!("gw-{}", uuid::Uuid::new_v4()), true),
    };
    msg["id"] = serde_json::Value::String(id.clone());
    let json = msg.to_string();
    (json.clone(), Some(InFlight { id, json, ours }))
}

/// Commands sent to the primary and not yet answered `done`, oldest first
type InFlightQueue = std::collections::VecDeque<InFlight>;

/// Most commands waiting for their `done` (more are refused, never dropped)
const MAX_IN_FLIGHT: usize = 64;

/// If `text` is a `done` for a command in flight: removes it, and says
/// whether the client should see it (only for ids the client chose)
fn take_done(text: &str, in_flight: &mut InFlightQueue) -> bool {
    if !text.contains("\"done\"") {
        return true;
    }
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(text) else {
        return true;
    };
    if msg["type"] != "done" {
        return true;
    }
    match in_flight.iter().position(|f| msg["id"] == f.id.as_str()) {
        Some(i) => {
            let f = in_flight.remove(i).expect("found above");
            !f.ours
        }
        None => true,
    }
}

async fn send_json(socket: &mut WebSocket, msg: &ServerMessage) -> bool {
    match serde_json::to_string(msg) {
        Ok(json) => send_text(socket, json).await,
        Err(_) => true,
    }
}

/// Send to the player; false when they are gone, which one who stopped
/// reading counts as (the primary's news of a kick would wait behind them)
async fn send_text(socket: &mut WebSocket, text: String) -> bool {
    let sent = socket.send(Message::Text(text.into()));
    matches!(tokio::time::timeout(SEND_TIMEOUT, sent).await, Ok(Ok(())))
}

/// A client's ping, as text
const PING: &str = r#"{"type":"ping"}"#;

/// Relay a player's connection to their session on the primary, following
/// failovers
async fn relay(mut socket: WebSocket, state: AppState, open: GameOpen) {
    let Some((_, security)) = state.raft_writer.cluster().cloned() else {
        return;
    };
    // Until a session is open, try whichever node is primary now: one that
    // died refuses quickly, and an election names the next
    let mut deadline = tokio::time::Instant::now() + PRIMARY_WAIT;
    // The player was told about the current outage
    let mut notified = false;
    let mut liveness = Liveness::new(state.ping_every);
    // The command sent and not yet saved: sent again after a failover
    let mut in_flight = InFlightQueue::new();
    loop {
        let opened = match primary_addr(&state) {
            Some(addr) => transport::open_game_session(&addr, &security, &open)
                .await
                .map(|remote| (addr, remote))
                .map_err(|e| e.to_string()),
            None => Err("no primary".to_string()),
        };
        let (addr, mut remote) = match opened {
            Ok(opened) => opened,
            Err(e) if tokio::time::Instant::now() < deadline => {
                tracing::debug!("gateway: no session yet: {}", e);
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            Err(e) => {
                warn!("gateway: giving up on a primary: {}", e);
                let _ = send_json(
                    &mut socket,
                    &ServerMessage::Error {
                        message: "The world is unavailable (no primary). Try again later."
                            .to_string(),
                    },
                )
                .await;
                return;
            }
        };
        // Commands the lost primary may not have saved: again, in order,
        // same ids (not run twice if they were)
        let mut resent = true;
        for f in &in_flight {
            if !remote.send(&f.json).await {
                resent = false;
                break;
            }
        }
        // Whether this session got anything from the primary yet
        let mut live = false;
        let outcome = loop {
            if !resent {
                break Outcome::NotReady;
            }
            tokio::select! {
                () = primary_moved(&state, &addr) => {
                    break if live { Outcome::Lost } else { Outcome::NotReady };
                }
                due = liveness.ping_due() => {
                    let ping = socket.send(Message::Ping(Default::default()));
                    let sent = tokio::time::timeout(SEND_TIMEOUT, ping);
                    if !due || !matches!(sent.await, Ok(Ok(()))) {
                        break Outcome::ClientGone;
                    }
                    // The primary, for its part, hears that this node lives
                    if !remote.send(PING).await {
                        break Outcome::Lost;
                    }
                }
                incoming = socket.recv() => {
                    liveness.heard();
                    match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let (json, command) = tag_command(&text);
                        if let Some(command) = command {
                            // Bounded: never drop one silently; refuse more
                            if in_flight.len() >= MAX_IN_FLIGHT {
                                let refused = send_json(
                                    &mut socket,
                                    &ServerMessage::Error {
                                        message: "Too many commands waiting; slow down.".to_string(),
                                    },
                                )
                                .await;
                                if !refused {
                                    break Outcome::ClientGone;
                                }
                                continue;
                            }
                            in_flight.push_back(command);
                        }
                        if !remote.send(&json).await {
                            break Outcome::Lost;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break Outcome::ClientGone,
                    _ => {}
                }
                }
                frame = remote.recv() => match frame {
                    Some(GameFrame::Text(text)) => {
                        if !live {
                            live = true;
                            notified = false;
                        }
                        if take_done(&text, &mut in_flight)
                            && !send_text(&mut socket, text).await
                        {
                            break Outcome::ClientGone;
                        }
                    }
                    Some(GameFrame::End(reason)) if reason == transport::NOT_PRIMARY => {
                        break Outcome::NotReady
                    }
                    Some(GameFrame::End(_)) => break Outcome::Ended,
                    None if live => break Outcome::Lost,
                    None => break Outcome::NotReady,
                },
            }
        };
        match outcome {
            // Said, as a connection that just ends means that this node is
            // lost, and its player gets more time to come back
            Outcome::ClientGone => {
                let end = remote.end("the player left");
                let _ = tokio::time::timeout(SEND_TIMEOUT, end).await;
                return;
            }
            Outcome::Ended => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            Outcome::NotReady => {
                if tokio::time::Instant::now() >= deadline {
                    let _ = send_json(
                        &mut socket,
                        &ServerMessage::Error {
                            message: "The world is unavailable (no primary). Try again later."
                                .to_string(),
                        },
                    )
                    .await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Outcome::Lost => {
                info!("gateway: lost the primary at {}; reconnecting", addr);
                deadline = tokio::time::Instant::now() + PRIMARY_WAIT;
                if notified {
                    // Once per outage
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                notified = true;
                let still_here = send_json(
                    &mut socket,
                    &ServerMessage::Output {
                        text: if !in_flight.is_empty() {
                            "The world shimmers as the servers change hands. Your last \
                             command will be retried."
                        } else {
                            "The world shimmers as the servers change hands."
                        }
                        .to_string(),
                    },
                )
                .await;
                if !still_here {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal for too many logins says when to come back, on any node
    #[test]
    fn test_returned_headers() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        headers.insert("retry-after", HeaderValue::from_static("7"));
        headers.insert("content-length", HeaderValue::from_static("5"));
        let kept = returned_headers(&headers);
        let want = [("content-type", "text/plain"), ("retry-after", "7")];
        assert_eq!(kept, want.map(|(n, v)| (n.to_string(), v.to_string())));
    }

    /// Every unanswered command stays queued (several in flight at once),
    /// a done removes its own, and only client-chosen ids' dones are shown
    #[test]
    fn test_in_flight_queue() {
        let mut q = InFlightQueue::new();
        let (_, a) = tag_command(r#"{"type":"command","text":"get sword"}"#);
        let (_, b) = tag_command(r#"{"type":"command","text":"n","id":"mine"}"#);
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.ours && !b.ours);
        let a_id = a.id.clone();
        q.push_back(a);
        q.push_back(b);
        assert_eq!(q.len(), 2, "both in flight");
        assert!(
            take_done(r#"{"type":"done","id":"mine"}"#, &mut q),
            "client's id shown"
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, a_id, "the older one still queued");
        let done = format!(r#"{{"type":"done","id":"{}"}}"#, a_id);
        assert!(
            !take_done(&done, &mut q),
            "the gateway's own id is not shown"
        );
        assert!(q.is_empty());
        assert!(take_done(r#"{"type":"output","text":"hi"}"#, &mut q));
        assert!(tag_command(r#"{"type":"ping"}"#).1.is_none());
    }
}
