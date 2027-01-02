//! Cluster transport: Raft RPCs and cluster control between `mudd` nodes.
//!
//! One TLS listener per node (`--cluster-listen`). Following the sister
//! project roodb:
//! - raw TCP inside TLS, `TCP_NODELAY`, each frame sent as one write (two
//!   writes caused delayed-ACK stalls longer than the RPC timeout there);
//! - request frame `[kind u8][len u32 BE][JSON body]`, response frame
//!   `[status u8][len u32 BE][body]` (status 0: JSON reply, 1: error text);
//! - one persistent connection per peer, reconnected (and the request sent
//!   once more) when a kept connection turns out to be dead;
//! - every RPC under the timeout openraft passes (`soft_ttl`): openraft
//!   leaves timeouts to the transport;
//! - snapshots on a dedicated connection, streamed in 1 MiB chunks.
//!
//! Security: the server is verified against the cluster CA (certificates
//! carry the name [`SERVER_NAME`]); then the client sends `Hello` with the
//! shared secret, compared in constant time. Nothing else is accepted
//! before that.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use openraft::alias::{LogIdOf, SnapshotOf, VoteOf};
use openraft::async_runtime::WatchReceiver;
use openraft::error::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::v2::RaftNetworkV2;
use openraft::network::{RPCOption, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendError, AppendResult, SnapshotResponse, TransferLeaderRequest,
    TransferLeaderResponse, VoteRequest, VoteResponse,
};
use openraft::{BasicNode, OptionalSend};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{debug, warn};

use super::GameRaft;
use super::keys;
use super::snapshot::{SnapshotData, SnapshotMeta, SnapshotSource};
use super::types::{NodeId, TypeConfig};

/// The name every cluster certificate must carry (subjectAltName DNS), so
/// a node is verified whatever address it is reached at
pub const SERVER_NAME: &str = "mudd-cluster";

/// Largest frame accepted (a log batch can carry image data)
const MAX_FRAME: usize = 256 * 1024 * 1024;
/// Snapshot chunk size
const SNAPSHOT_CHUNK: usize = 1024 * 1024;
/// A snapshot transfer step that takes longer than this has stalled
const SNAPSHOT_STALL: Duration = Duration::from_secs(60);
/// TLS handshake plus Hello must finish within this
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for cluster control requests (join)
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause after a peer did not get its copy of the tables (a full disk on
/// either side, a link that breaks): each try writes and sends all of it
const COPY_RETRY: Duration = Duration::from_secs(10);

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Hello = 1,
    Vote = 2,
    AppendEntries = 3,
    // 4 was a snapshot held in memory (0.6.0); nodes that differ refuse
    // each other's snapshots
    SnapshotChunk = 5,
    Join = 6,
    Status = 7,
    Remove = 8,
    /// Forward an HTTP API request to the primary
    Http = 9,
    /// Open a player's game session on the primary; the connection then
    /// carries only that session's frames
    GameOpen = 10,
    /// A stepping-down leader hands leadership to a chosen voter
    TransferLeader = 11,
    /// Set an account's global level (through the leader)
    SetLevel = 12,
    /// A snapshot follows: a database file, in chunks
    SnapshotFile = 13,
    /// A member that moved says where it is now
    Address = 14,
    /// Whether a node would get this one's vote
    PreVote = 15,
    /// Replace the core mudlib on every node
    LoadMudlib = 16,
}

/// Frame tags on a game-session connection (after GameOpen)
const GAME_TEXT: u8 = 0x20;
/// Sent by the primary when it ends the session on purpose (the player was
/// replaced, refused, ...); a connection that drops without it is a failover
const GAME_END: u8 = 0x21;

/// The end reason from a node that is not (yet) the primary: the gateway
/// retries quietly, without telling the player anything changed
pub const NOT_PRIMARY: &str = "not primary";

impl Kind {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Kind::Hello,
            2 => Kind::Vote,
            3 => Kind::AppendEntries,
            5 => Kind::SnapshotChunk,
            6 => Kind::Join,
            7 => Kind::Status,
            8 => Kind::Remove,
            9 => Kind::Http,
            10 => Kind::GameOpen,
            11 => Kind::TransferLeader,
            12 => Kind::SetLevel,
            13 => Kind::SnapshotFile,
            14 => Kind::Address,
            15 => Kind::PreVote,
            16 => Kind::LoadMudlib,
            _ => return None,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Hello {
    secret: Vec<u8>,
    /// The schema version of a node's database (absent: an administration
    /// tool, or a 0.6.0 node)
    #[serde(default)]
    schema_version: Option<i64>,
    /// The cluster the node belongs to, if it knows
    #[serde(default)]
    cluster_id: Option<String>,
    /// Where the node can be called back
    #[serde(default)]
    advertise: Option<String>,
    /// The one node this is for, if it is for no other
    #[serde(default)]
    for_node: Option<NodeId>,
}

/// A follower's answer to AppendEntries, as nodes send it to each other
///
/// Our own type, not openraft's, so that an openraft upgrade cannot change
/// what nodes of different versions say to each other during a rolling
/// upgrade. It carries no log positions: the leader knows what it sent.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum AppendReply {
    Success,
    Conflict,
    HigherVote(VoteOf<TypeConfig>),
}

impl From<AppendResult<TypeConfig>> for AppendReply {
    fn from(result: AppendResult<TypeConfig>) -> Self {
        match result {
            Ok(_) => Self::Success,
            // The hint only speeds up finding where the logs diverge
            Err(AppendError::Conflict { log_id: _, hint: _ }) => Self::Conflict,
            Err(AppendError::HigherVote(vote)) => Self::HigherVote(vote),
        }
    }
}

impl AppendReply {
    /// What openraft's leader expects, given the log positions of the request
    /// this answers; an error if the reply makes no sense for that request
    fn into_append_result(
        self,
        prev_log_id: Option<LogIdOf<TypeConfig>>,
        last_log_id: Option<LogIdOf<TypeConfig>>,
    ) -> Result<AppendResult<TypeConfig>, String> {
        match self {
            Self::Success => Ok(Ok(last_log_id)),
            Self::HigherVote(vote) => Ok(Err(AppendError::HigherVote(vote))),
            Self::Conflict => {
                let log_id =
                    prev_log_id.ok_or("peer reported a conflict before the first log entry")?;
                Ok(Err(AppendError::Conflict { log_id, hint: None }))
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SnapshotHeader {
    vote: VoteOf<TypeConfig>,
    meta: SnapshotMeta,
    /// Schema version of the tables (only the same version installs)
    schema_version: i64,
    /// Size of the file that follows
    len: u64,
}

/// A node asking to join: the address peers reach it at
#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub advertise: String,
    /// What the node answers who calls it there, until it is in: shows that
    /// it is the one at that address (absent from an older version)
    #[serde(default)]
    pub proof: Option<String>,
}

/// What is found at the address that a new node gives
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// That node
    TheNewNode,
    /// A node in a cluster
    Another,
    /// Nobody, or nobody that answers: why
    Nobody(String),
}

/// The answer to callers while this node is not in a cluster
fn starting(proof: &str) -> String {
    format!("this node is starting ({proof})")
}

/// Call at the address that a new node gives
pub(super) async fn find(addr: &str, proof: &str, security: &ClusterSecurity) -> Found {
    match connect(addr, security, None).await {
        Ok(_) => Found::Another,
        Err(e) if e.to_string() == starting(proof) => Found::TheNewNode,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Found::Another,
        Err(e) => Found::Nobody(e.to_string()),
    }
}

/// The answer to a join request
#[derive(Debug, Serialize, Deserialize)]
pub enum JoinReply {
    /// Admitted: the node's id. It is a learner now, and becomes a voter
    /// once it has the data.
    Joined { node_id: NodeId },
    /// Ask the leader instead (its address, if known)
    NotLeader { leader: Option<String> },
    /// Not as it is, and why: asking again does not help
    Refused(String),
}

/// A member saying where peers reach it now
#[derive(Debug, Serialize, Deserialize)]
pub struct AddressRequest {
    pub node_id: NodeId,
    pub addr: String,
}

/// One member as `status` reports it
#[derive(Debug, Serialize, Deserialize)]
pub struct MemberStatus {
    pub node_id: NodeId,
    pub addr: String,
    /// Counts toward the majority that a change needs (false: stands by)
    pub voter: bool,
    /// As the leader sees it: how long ago it answered (absent: not since
    /// this leader took over)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_contact_ms: Option<u64>,
    /// As the leader sees it: how much of the log it has
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_index: Option<u64>,
    /// Why this node cannot reach it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A node's view of the cluster (`mudd_admin cluster status`)
#[derive(Debug, Serialize, Deserialize)]
pub struct ClusterStatus {
    pub node_id: NodeId,
    pub leader: Option<NodeId>,
    pub members: Vec<MemberStatus>,
    pub last_log_index: Option<u64>,
    pub last_applied_index: Option<u64>,
}

/// Remove a node from the cluster
#[derive(Debug, Serialize, Deserialize)]
pub struct RemoveRequest {
    pub node_id: NodeId,
}

/// Set an account's global level (admin, owner or none)
#[derive(Debug, Serialize, Deserialize)]
pub struct SetLevelRequest {
    pub username: String,
    pub level: String,
}

/// The core mudlib's files, for new worlds: name and source of each
#[derive(Debug, Serialize, Deserialize)]
pub struct LoadMudlibRequest {
    pub files: Vec<(String, String)>,
}

/// The answer to a request the leader carries out
#[derive(Debug, Serialize, Deserialize)]
pub enum LeaderReply {
    Done,
    NotLeader { leader: Option<String> },
    Refused(String),
}

/// An HTTP API request forwarded from a gateway to the primary
#[derive(Debug, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    /// Path and query
    pub uri: String,
    /// The headers the API reads (authorization, content-type)
    pub headers: Vec<(String, String)>,
    /// Body, base64
    pub body: String,
}

/// The primary's response to a forwarded request
#[derive(Debug, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Body, base64
    pub body: String,
}

/// Opens a player's session on the primary
#[derive(Debug, Serialize, Deserialize)]
pub struct GameOpen {
    pub universe: String,
    pub token: String,
}

type BoxFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// Serves forwarded HTTP requests (installed by the API layer)
pub type HttpHook = Arc<dyn Fn(HttpRequest) -> BoxFuture<HttpResponse> + Send + Sync>;
/// Serves a forwarded game session until it ends (installed by the API layer)
pub type GameHook = Arc<dyn Fn(GameOpen, GameStream) -> BoxFuture<()> + Send + Sync>;
/// Sets a global level through Raft (installed by the API layer)
pub type LevelHook = Arc<dyn Fn(SetLevelRequest) -> BoxFuture<Result<(), String>> + Send + Sync>;

/// A game session's frames over a cluster connection, from either end.
/// Tasks read and write it, so that `recv`, `send` and `end` are
/// cancel-safe: giving up on a send never leaves half a frame behind.
pub struct GameStream {
    incoming: tokio::sync::mpsc::Receiver<GameFrame>,
    /// Text for the writer task; None once the session was ended
    outgoing: Option<tokio::sync::mpsc::Sender<String>>,
    /// Why the session ended, sent after the last text
    ending: Arc<std::sync::OnceLock<String>>,
    /// Ends by itself once `outgoing` is gone and written
    writer: tokio::task::JoinHandle<()>,
    /// Aborted on drop, so that dropping the stream closes the connection
    /// (the other end then sees it end)
    reader: tokio::task::JoinHandle<()>,
}

/// Texts waiting for a slow peer before `send` waits too
const GAME_QUEUE: usize = 16;

/// How long one frame may take to write before the peer counts as gone.
/// Longer than either end waits for a player who stopped reading, so that a
/// session's end still arrives.
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// Write queued texts, then the end if there is one
async fn write_game_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut texts: tokio::sync::mpsc::Receiver<String>,
    ending: Arc<std::sync::OnceLock<String>>,
) {
    while let Some(text) = texts.recv().await {
        let write = write_frame(&mut writer, GAME_TEXT, text.as_bytes());
        if !matches!(timeout(FRAME_TIMEOUT, write).await, Ok(Ok(()))) {
            return;
        }
    }
    if let Some(reason) = ending.get() {
        let write = write_frame(&mut writer, GAME_END, reason.as_bytes());
        let _ = timeout(FRAME_TIMEOUT, write).await;
    }
}

impl Drop for GameStream {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// What the other end sent
#[derive(Debug)]
pub enum GameFrame {
    Text(String),
    /// Ended on purpose (with the reason)
    End(String),
}

impl GameStream {
    fn new<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S) -> Self {
        let (mut reader, writer) = tokio::io::split(stream);
        let (tx, incoming) = tokio::sync::mpsc::channel(64);
        let reader = tokio::spawn(async move {
            loop {
                let frame = match read_frame(&mut reader, MAX_FRAME).await {
                    Ok((GAME_TEXT, body)) => {
                        GameFrame::Text(String::from_utf8_lossy(&body).into_owned())
                    }
                    Ok((GAME_END, body)) => {
                        let _ = tx
                            .send(GameFrame::End(String::from_utf8_lossy(&body).into_owned()))
                            .await;
                        return;
                    }
                    Ok(_) | Err(_) => return,
                };
                if tx.send(frame).await.is_err() {
                    return;
                }
            }
        });
        let (outgoing, texts) = tokio::sync::mpsc::channel(GAME_QUEUE);
        let ending = Arc::new(std::sync::OnceLock::new());
        let writer = tokio::spawn(write_game_frames(writer, texts, ending.clone()));
        Self {
            incoming,
            outgoing: Some(outgoing),
            ending,
            writer,
            reader,
        }
    }

    /// The next frame; None when the connection dropped
    pub async fn recv(&mut self) -> Option<GameFrame> {
        self.incoming.recv().await
    }

    /// Send text; false if the connection is gone
    pub async fn send(&mut self, text: &str) -> bool {
        match &self.outgoing {
            Some(outgoing) => outgoing.send(text.to_string()).await.is_ok(),
            None => false,
        }
    }

    /// End the session on purpose, and wait until that is written. Given up
    /// on, it is still written once the peer reads again.
    pub async fn end(&mut self, reason: &str) {
        let _ = self.ending.set(reason.to_string());
        if self.outgoing.take().is_some() {
            let _ = (&mut self.writer).await;
        }
    }
}

/// Open a player's game session on the node at `addr` (the primary)
pub async fn open_game_session(
    addr: &str,
    security: &ClusterSecurity,
    open: &GameOpen,
) -> io::Result<GameStream> {
    let mut stream = connect(addr, security, None).await?;
    write_frame(&mut stream, Kind::GameOpen as u8, &encode(open)?).await?;
    Ok(GameStream::new(stream))
}

// ---------------------------------------------------------------------------
// Security
// ---------------------------------------------------------------------------

/// The cluster's TLS configuration and shared secret, supplied by the
/// operator (see admin.md)
#[derive(Debug, Clone)]
pub struct ClusterFiles {
    /// This node's certificate (PEM), signed by the cluster CA, with
    /// subjectAltName DNS:mudd-cluster
    pub cert: PathBuf,
    /// Its private key (PEM)
    pub key: PathBuf,
    /// The cluster CA certificate (PEM)
    pub ca: PathBuf,
    /// The shared secret (at least 16 bytes; surrounding whitespace ignored)
    pub secret: PathBuf,
}

/// Loaded TLS configurations and the secret
pub struct ClusterSecurity {
    server: Arc<rustls::ServerConfig>,
    client: Arc<rustls::ClientConfig>,
    secret: Vec<u8>,
    /// Sent in `Hello`
    schema_version: Option<i64>,
    /// Also sent, once known (see `identity`)
    cluster_id: std::sync::RwLock<Option<String>>,
    /// Also sent: this node's address (a tool has none)
    advertise: std::sync::OnceLock<String>,
    /// What went wrong last, by address, where the last connection failed
    problems: std::sync::Mutex<BTreeMap<String, String>>,
}

impl std::fmt::Debug for ClusterSecurity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClusterSecurity { .. }")
    }
}

fn read_pem_certs(path: &Path) -> anyhow::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    use rustls::pki_types::pem::PemObject;
    let certs = rustls::pki_types::CertificateDer::pem_file_iter(path)
        .map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e))?;
    if certs.is_empty() {
        anyhow::bail!("{}: no certificate found", path.display());
    }
    Ok(certs)
}

fn read_secret(path: &Path) -> anyhow::Result<Vec<u8>> {
    let secret = std::fs::read(path).map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e))?;
    let secret = secret.trim_ascii().to_vec();
    if secret.len() < 16 {
        anyhow::bail!(
            "{}: the cluster secret must be at least 16 bytes",
            path.display()
        );
    }
    Ok(secret)
}

fn client_config(
    provider: Arc<rustls::crypto::CryptoProvider>,
    ca: &Path,
) -> anyhow::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for ca in read_pem_certs(ca)? {
        roots.add(ca)?;
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

impl ClusterSecurity {
    /// For a tool that only connects (mudd_admin): the CA and the secret,
    /// no certificate of its own; it cannot serve
    pub fn client_only(ca: &Path, secret: &Path) -> anyhow::Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client = client_config(provider.clone(), ca)?;
        // A server config nobody will use (no certificate to serve with)
        let server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(rustls::server::ResolvesServerCertUsingSni::new()));
        Ok(Self {
            server: Arc::new(server),
            client: Arc::new(client),
            secret: read_secret(secret)?,
            schema_version: None,
            cluster_id: Default::default(),
            advertise: Default::default(),
            problems: Default::default(),
        })
    }

    /// This node's address, for those it calls
    pub(super) fn introduce(&self, advertise: &str) {
        let _ = self.advertise.set(advertise.to_string());
    }

    /// Why the last connection to `addr` failed, if it did
    pub(super) fn problem(&self, addr: &str) -> Option<String> {
        let problems = self.problems.lock().unwrap_or_else(|e| e.into_inner());
        problems.get(addr).cloned()
    }

    fn note_problem(&self, addr: &str, problem: Option<String>) {
        let mut problems = self.problems.lock().unwrap_or_else(|e| e.into_inner());
        match problem {
            Some(problem) => problems.insert(addr.to_string(), problem),
            None => problems.remove(addr),
        };
    }

    fn cluster_id(&self) -> Option<String> {
        let id = self.cluster_id.read().unwrap_or_else(|e| e.into_inner());
        id.clone()
    }

    /// Find out which cluster this node belongs to, unless it is known. Not
    /// before its tables are that cluster's.
    pub(super) async fn learn_cluster_id(&self, pool: &sqlx::SqlitePool) -> io::Result<()> {
        if self.cluster_id().is_none() {
            let id = super::identity::read(pool).await?;
            *self.cluster_id.write().unwrap_or_else(|e| e.into_inner()) = id;
        }
        Ok(())
    }

    /// From the secret the cluster made for itself (see `invitation`)
    ///
    /// `schema_version` is of a server's database; a tool has none.
    pub fn from_secret(
        secret: &super::invitation::ClusterSecret,
        schema_version: Option<i64>,
    ) -> anyhow::Result<Self> {
        let (server, client) = super::keys::tls(secret)?;
        Ok(Self {
            server: Arc::new(server),
            client: Arc::new(client),
            secret: super::keys::password(secret),
            schema_version,
            cluster_id: Default::default(),
            advertise: Default::default(),
            problems: Default::default(),
        })
    }

    /// From the operator's own certificates and secret
    pub fn load(files: &ClusterFiles) -> anyhow::Result<Self> {
        use rustls::pki_types::pem::PemObject;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let certs = read_pem_certs(&files.cert)?;
        let key = rustls::pki_types::PrivateKeyDer::from_pem_file(&files.key)
            .map_err(|e| anyhow::anyhow!("{}: {}", files.key.display(), e))?;
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        let client = client_config(provider, &files.ca)?;
        Ok(Self {
            server: Arc::new(server),
            client: Arc::new(client),
            secret: read_secret(&files.secret)?,
            schema_version: Some(crate::db::SCHEMA_VERSION),
            cluster_id: Default::default(),
            advertise: Default::default(),
            problems: Default::default(),
        })
    }
}

/// Constant-time comparison (no early exit on the first difference)
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= (*x ^ b.get(i).copied().unwrap_or(!*x)) as usize;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

/// Write one frame in a single write
async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, tag: u8, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut buf = Vec::with_capacity(5 + body.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(body);
    w.write_all(&buf).await?;
    w.flush().await
}

/// Read one frame (tag, body), refusing bodies over `limit`
async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, limit: usize) -> io::Result<(u8, Vec<u8>)> {
    let tag = r.read_u8().await?;
    let len = r.read_u32().await? as usize;
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {} bytes exceeds {}", len, limit),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok((tag, body))
}

/// Bodies are JSON: log entries carry SQL parameters as `serde_json::Value`,
/// which a non-self-describing format (bincode) cannot decode. Snapshot
/// data travels as raw chunk frames.
fn encode<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(io::Error::other)
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    serde_json::from_slice(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Read a response frame: the reply, or the peer's error text
async fn read_reply<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
) -> io::Result<Result<T, String>> {
    let (status, body) = read_frame(r, MAX_FRAME).await?;
    match status {
        0 => Ok(Ok(decode(&body)?)),
        _ => Ok(Err(String::from_utf8_lossy(&body).into_owned())),
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

type ClientStream = tokio_rustls::client::TlsStream<TcpStream>;

/// Open an authenticated connection: TCP, TLS (server verified against the
/// CA as SERVER_NAME), then Hello with the secret
async fn connect(
    addr: &str,
    security: &ClusterSecurity,
    for_node: Option<NodeId>,
) -> io::Result<ClientStream> {
    let attempt = async {
        let tcp = TcpStream::connect(addr).await?;
        tcp.set_nodelay(true)?;
        let name =
            rustls::pki_types::ServerName::try_from(SERVER_NAME).map_err(io::Error::other)?;
        let mut tls = tokio_rustls::TlsConnector::from(security.client.clone())
            .connect(name, tcp)
            .await?;
        write_frame(
            &mut tls,
            Kind::Hello as u8,
            &encode(&Hello {
                secret: security.secret.clone(),
                schema_version: security.schema_version,
                cluster_id: security.cluster_id(),
                advertise: security.advertise.get().cloned(),
                for_node,
            })?,
        )
        .await?;
        match read_reply::<_, ()>(&mut tls).await? {
            Ok(()) => Ok(tls),
            Err(e) => Err(io::Error::new(io::ErrorKind::PermissionDenied, e)),
        }
    };
    let connected = tokio::time::timeout(HANDSHAKE_TIMEOUT, attempt)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake timed out"))
        .flatten();
    let problem = connected.as_ref().err().map(|e| e.to_string());
    security.note_problem(addr, problem);
    connected
}

/// A peer's address and the connection kept to it between requests
pub struct PeerClient {
    addr: String,
    /// The node that must answer there (None: whichever does)
    node: Option<NodeId>,
    security: Arc<ClusterSecurity>,
    /// Taken out for the length of a request and put back only once it has
    /// been answered, so a failed or abandoned request leaves none behind
    stream: Mutex<Option<ClientStream>>,
}

impl PeerClient {
    pub fn new(addr: impl Into<String>, security: Arc<ClusterSecurity>) -> Self {
        Self {
            addr: addr.into(),
            node: None,
            security,
            stream: Mutex::new(None),
        }
    }

    /// For one node and no other. An address can be out of date, or wrong: a
    /// leader that found another node there, or itself, would count that
    /// one's log twice toward a majority.
    pub fn for_node(node: NodeId, addr: impl Into<String>, security: Arc<ClusterSecurity>) -> Self {
        Self {
            node: Some(node),
            ..Self::new(addr, security)
        }
    }

    async fn exchange<Resp: DeserializeOwned>(
        &self,
        kind: Kind,
        body: &[u8],
    ) -> io::Result<Result<Resp, String>> {
        let kept = self.stream.lock().await.take();
        let reused = kept.is_some();
        let mut stream = match kept {
            Some(s) => s,
            None => connect(&self.addr, &self.security, self.node).await?,
        };
        let result = async {
            write_frame(&mut stream, kind as u8, body).await?;
            read_reply(&mut stream).await
        }
        .await;
        let (stream, result) = match result {
            // A kept connection may have died meanwhile (the peer
            // restarted): try once more on a new one
            Err(_) if reused => {
                let mut fresh = connect(&self.addr, &self.security, self.node).await?;
                write_frame(&mut fresh, kind as u8, body).await?;
                let r = read_reply(&mut fresh).await?;
                (fresh, r)
            }
            Err(e) => return Err(e),
            Ok(r) => (stream, r),
        };
        *self.stream.lock().await = Some(stream);
        Ok(result)
    }

    /// Send one request and read its reply within `limit`
    async fn request<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        kind: Kind,
        request: &Req,
        limit: Duration,
    ) -> Result<Resp, String> {
        let body = encode(request).map_err(|e| e.to_string())?;
        self.request_encoded(kind, &body, limit).await
    }

    async fn request_encoded<Resp: DeserializeOwned>(
        &self,
        kind: Kind,
        body: &[u8],
        limit: Duration,
    ) -> Result<Resp, String> {
        match tokio::time::timeout(limit, self.exchange(kind, body)).await {
            Ok(Ok(Ok(reply))) => Ok(reply),
            Ok(Ok(Err(remote))) => Err(format!("{} ({:?}): {}", self.addr, kind, remote)),
            Ok(Err(e)) => Err(format!("{} ({:?}): {}", self.addr, kind, e)),
            Err(_) => Err(format!(
                "{} ({:?}): no reply within {:?}",
                self.addr, kind, limit
            )),
        }
    }

    /// Ask to join the cluster
    pub async fn join(&self, advertise: &str, proof: &str) -> Result<JoinReply, String> {
        self.request(
            Kind::Join,
            &JoinRequest {
                advertise: advertise.to_string(),
                proof: Some(proof.to_string()),
            },
            CONTROL_TIMEOUT,
        )
        .await
    }

    /// Say where a member is now
    pub async fn set_address(&self, node_id: NodeId, addr: &str) -> Result<LeaderReply, String> {
        let request = AddressRequest {
            node_id,
            addr: addr.to_string(),
        };
        self.request(Kind::Address, &request, CONTROL_TIMEOUT).await
    }

    /// Forward an HTTP request
    pub async fn http(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        // A script run can take a while
        self.request(Kind::Http, request, Duration::from_secs(120))
            .await
    }

    /// Set an account's global level
    pub async fn set_level(&self, username: &str, level: &str) -> Result<LeaderReply, String> {
        let request = SetLevelRequest {
            username: username.to_string(),
            level: level.to_string(),
        };
        self.request(Kind::SetLevel, &request, CONTROL_TIMEOUT)
            .await
    }

    /// This node's view of the cluster
    pub async fn status(&self) -> Result<ClusterStatus, String> {
        self.request(Kind::Status, &(), CONTROL_TIMEOUT).await
    }

    /// Replace the core mudlib
    pub async fn load_mudlib(&self, files: &[(String, String)]) -> Result<LeaderReply, String> {
        let request = LoadMudlibRequest {
            files: files.to_vec(),
        };
        self.request(Kind::LoadMudlib, &request, CONTROL_TIMEOUT)
            .await
    }

    /// Ask to remove a node
    pub async fn remove(&self, node_id: NodeId) -> Result<LeaderReply, String> {
        self.request(Kind::Remove, &RemoveRequest { node_id }, CONTROL_TIMEOUT)
            .await
    }

    /// [`Self::send_snapshot`]; a failure is logged, and followed by a pause,
    /// as openraft tries again at once and says nothing
    async fn send_snapshot_or_pause(
        &self,
        vote: VoteOf<TypeConfig>,
        source: SnapshotSource,
    ) -> io::Result<Result<SnapshotResponse<TypeConfig>, String>> {
        let sent = self.send_snapshot(vote, source).await;
        let why = match &sent {
            Ok(Ok(_)) => return sent,
            Ok(Err(refusal)) => refusal.clone(),
            Err(e) => e.to_string(),
        };
        // (one that is down is reported as such, by the leader)
        if self.security.problem(&self.addr).is_none() {
            warn!(
                "cluster: the server at {} did not get its copy of the game's data: {}; trying \
                 again (its log may say more)",
                self.addr, why
            );
        }
        tokio::time::sleep(COPY_RETRY).await;
        sent
    }

    /// Copy this node's tables and stream the copy on a dedicated connection
    async fn send_snapshot(
        &self,
        vote: VoteOf<TypeConfig>,
        source: SnapshotSource,
    ) -> io::Result<Result<SnapshotResponse<TypeConfig>, String>> {
        // First of all, whether anyone is there to copy for
        let mut stream = connect(&self.addr, &self.security, self.node).await?;
        let (meta, schema_version, file) = source.copy().await?;
        let mut data = tokio::fs::File::open(file.path()).await?;
        let header = SnapshotHeader {
            vote,
            meta,
            schema_version,
            len: data.metadata().await?.len(),
        };
        send_step(&mut stream, Kind::SnapshotFile, &encode(&header)?).await?;
        let mut chunk = vec![0u8; SNAPSHOT_CHUNK];
        loop {
            let n = data.read(&mut chunk).await?;
            send_step(&mut stream, Kind::SnapshotChunk, &chunk[..n]).await?;
            // (an empty chunk ends the transfer)
            if n == 0 {
                break;
            }
        }
        // Installing takes a while on the receiver
        tokio::time::timeout(SNAPSHOT_STALL * 10, read_reply(&mut stream))
            .await
            .map_err(|_| stalled())?
    }
}

fn stalled() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "snapshot transfer stalled")
}

/// Write one frame of a snapshot transfer
async fn send_step(stream: &mut ClientStream, kind: Kind, body: &[u8]) -> io::Result<()> {
    tokio::time::timeout(SNAPSHOT_STALL, write_frame(stream, kind as u8, body))
        .await
        .map_err(|_| stalled())?
}

// ---------------------------------------------------------------------------
// openraft network
// ---------------------------------------------------------------------------

/// Creates a client per peer, at the address in the replicated membership
pub struct ClusterNetwork {
    security: Option<Arc<ClusterSecurity>>,
}

impl ClusterNetwork {
    /// Without security (single-node mode) every peer is unreachable
    pub fn new(security: Option<Arc<ClusterSecurity>>) -> Self {
        Self { security }
    }
}

impl RaftNetworkFactory<TypeConfig> for ClusterNetwork {
    type Network = PeerNetwork;

    async fn new_client(&mut self, target: NodeId, node: &BasicNode) -> Self::Network {
        PeerNetwork {
            target,
            client: self
                .security
                .clone()
                .filter(|_| !node.addr.is_empty())
                .map(|security| PeerClient::for_node(target, node.addr.clone(), security)),
        }
    }
}

/// The network to one peer
pub struct PeerNetwork {
    target: NodeId,
    client: Option<PeerClient>,
}

impl PeerNetwork {
    fn client(&self) -> Result<&PeerClient, Unreachable<TypeConfig>> {
        self.client.as_ref().ok_or_else(|| {
            Unreachable::from_string(format!(
                "node {}: no cluster transport or address",
                self.target
            ))
        })
    }
}

/// How long a peer may take to receive this many bytes of log entries and
/// store them
fn append_limit(bytes: usize) -> Duration {
    const STORE: Duration = Duration::from_secs(2);
    const SLOWEST_LINK: f64 = 1_000_000.0; // bytes per second
    STORE + Duration::from_secs_f64(bytes as f64 / SLOWEST_LINK)
}

impl RaftNetworkV2<TypeConfig> for PeerNetwork {
    type SnapshotData = SnapshotData;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        // The reply says only success, conflict or a higher vote; the log
        // positions it refers to are the ones sent
        let prev_log_id = rpc.prev_log_id;
        let last_log_id = rpc.last_log_id();
        let client = self.client().map_err(RPCError::Unreachable)?;
        let unreachable = |e: String| RPCError::Unreachable(Unreachable::from_string(e));
        // openraft allows a heartbeat's time. Heartbeats go by themselves;
        // entries have to be sent, and synced over there.
        let body = encode(&rpc).map_err(|e| unreachable(e.to_string()))?;
        let limit = if rpc.entries.is_empty() {
            option.soft_ttl()
        } else {
            append_limit(body.len())
        };
        let reply: AppendReply = client
            .request_encoded(Kind::AppendEntries, &body, limit)
            .await
            .map_err(unreachable)?;
        reply
            .into_append_result(prev_log_id, last_log_id)
            .map_err(unreachable)
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let client = self.client().map_err(RPCError::Unreachable)?;
        client
            .request(Kind::Vote, &rpc, option.soft_ttl())
            .await
            .map_err(|e| RPCError::Unreachable(Unreachable::from_string(e)))
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let client = self.client().map_err(RPCError::Unreachable)?;
        client
            .request(Kind::PreVote, &rpc, option.soft_ttl())
            .await
            .map_err(|e| RPCError::Unreachable(Unreachable::from_string(e)))
    }

    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfig>, RPCError<TypeConfig>> {
        let client = self.client().map_err(RPCError::Unreachable)?;
        client
            .request(Kind::TransferLeader, &rpc, option.soft_ttl())
            .await
            .map_err(|e| RPCError::Unreachable(Unreachable::from_string(e)))
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Self::SnapshotData>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let client = self.client().map_err(StreamingError::Unreachable)?;
        let SnapshotData::Own(source) = snapshot.snapshot else {
            let why = "a received snapshot is installed, not sent on";
            return Err(StreamingError::Unreachable(Unreachable::from_string(why)));
        };
        let send = client.send_snapshot_or_pause(vote, source);
        tokio::select! {
            closed = cancel => Err(StreamingError::Closed(closed)),
            result = send => match result {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(remote)) => {
                    Err(StreamingError::Unreachable(Unreachable::from_string(remote)))
                }
                Err(e) => Err(StreamingError::Unreachable(Unreachable::new(&e))),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// What the cluster port serves
pub struct ClusterService {
    pub(super) security: Option<Arc<ClusterSecurity>>,
    pub(super) raft: GameRaft,
    /// This node's database (reads: cluster_nodes)
    pub(super) pool: sqlx::SqlitePool,
    /// Installed by the API layer once its router exists
    http: std::sync::OnceLock<HttpHook>,
    game: std::sync::OnceLock<GameHook>,
    level: std::sync::OnceLock<LevelHook>,
    /// Where a received snapshot goes
    snapshots: SnapshotSource,
    /// One snapshot received at a time
    receiving_snapshot: Mutex<()>,
    /// Requests to change the membership are carried out one at a time
    pub(super) changing: Mutex<()>,
    /// What a peer said that takes this node for one of another cluster
    mistaken: std::sync::Mutex<Option<String>>,
}

impl ClusterService {
    /// (`security` is for calling at other nodes)
    pub fn new(
        raft: GameRaft,
        pool: sqlx::SqlitePool,
        snapshots: SnapshotSource,
        security: Option<Arc<ClusterSecurity>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            security,
            snapshots,
            raft,
            pool,
            http: std::sync::OnceLock::new(),
            game: std::sync::OnceLock::new(),
            level: std::sync::OnceLock::new(),
            receiving_snapshot: Mutex::new(()),
            changing: Mutex::new(()),
            mistaken: Default::default(),
        })
    }

    /// A peer takes this node for one of its cluster (said again with every
    /// call, and logged once)
    /// Why a caller is refused that looks for another node, if it does
    fn not_for(&self, node: Option<NodeId>) -> Option<String> {
        let own = self.raft.metrics().borrow_watched().id;
        let other = node.filter(|node| *node != own)?;
        Some(format!(
            "server {own} is at this address, not server {other}"
        ))
    }

    fn note_mistaken(&self, why: &str) {
        let mut said = self.mistaken.lock().unwrap_or_else(|e| e.into_inner());
        if said.as_deref() != Some(why) {
            warn!("cluster: refused a peer: {}", why);
            *said = Some(why.to_string());
        }
    }

    /// Install the handlers for forwarded HTTP requests and game sessions
    pub fn set_hooks(&self, http: HttpHook, game: GameHook, level: LevelHook) {
        let _ = self.http.set(http);
        let _ = self.game.set(game);
        let _ = self.level.set(level);
    }

    /// The leader's cluster address, if known and not this node
    pub fn leader_addr(&self) -> Option<String> {
        self.not_leader().flatten()
    }

    fn status(&self) -> ClusterStatus {
        let m = self.raft.metrics().borrow_watched().clone();
        let membership = m.membership_config.membership();
        let voters: std::collections::BTreeSet<NodeId> = membership.voter_ids().collect();
        ClusterStatus {
            node_id: m.id,
            // (not itself if it has lost the majority)
            leader: m
                .current_leader
                .filter(|id| *id != m.id || super::membership::lease_left(&m).is_some()),
            members: membership
                .nodes()
                .map(|(id, node)| MemberStatus {
                    node_id: *id,
                    addr: node.addr.clone(),
                    voter: voters.contains(id),
                    last_contact_ms: super::voters::last_contact(&m, *id)
                        .map(|ago| ago.as_millis() as u64),
                    log_index: m
                        .replication
                        .as_ref()
                        .and_then(|r| Some(r.get(id)?.as_ref()?.index)),
                    problem: self.security.as_ref().and_then(|s| s.problem(&node.addr)),
                })
                .collect(),
            last_log_index: m.last_log_index,
            last_applied_index: m.last_applied.map(|l| l.index),
        }
    }

    /// The leader's address if this node is not the leader
    pub(super) fn not_leader(&self) -> Option<Option<String>> {
        let m = self.raft.metrics().borrow_watched().clone();
        if super::membership::lease_left(&m).is_some() {
            return None;
        }
        Some(m.current_leader.and_then(|id| {
            m.membership_config
                .membership()
                .get_node(&id)
                .map(|n| n.addr.clone())
                .filter(|a| !a.is_empty())
        }))
    }

    async fn handle_load_mudlib(&self, request: LoadMudlibRequest) -> LeaderReply {
        if let Some(leader) = self.not_leader() {
            return LeaderReply::NotLeader { leader };
        }
        let statements = crate::init::mudlib_statements(&request.files);
        let write = super::Request::batch(statements);
        let _turn = match crate::db::run::write_turn().await {
            Ok(turn) => turn,
            Err(e) => return LeaderReply::Refused(e.to_string()),
        };
        let saved = self.raft.client_write(write);
        let saved = super::membership::while_leading(&self.raft, async { Ok(saved.await?.data) });
        match saved.await {
            Ok(saved) if saved.success => LeaderReply::Done,
            Ok(failed) => LeaderReply::Refused(failed.error.unwrap_or_default()),
            Err(e) => LeaderReply::Refused(e.to_string()),
        }
    }

    /// Answer one request frame
    async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
        self: &Arc<Self>,
        stream: &mut S,
        kind: Kind,
        body: Vec<u8>,
    ) -> io::Result<()> {
        let reply: Result<Vec<u8>, String> = match kind {
            Kind::Vote => match decode::<VoteRequest<TypeConfig>>(&body) {
                Ok(rpc) => match self.raft.vote(rpc).await {
                    Ok(r) => encode(&r).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            },
            Kind::PreVote => match decode::<VoteRequest<TypeConfig>>(&body) {
                Ok(rpc) => match self.raft.pre_vote(rpc).await {
                    Ok(r) => encode(&r).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            },
            Kind::AppendEntries => match decode::<AppendEntriesRequest<TypeConfig>>(&body) {
                Ok(rpc) => match self.raft.append_entries(rpc).await {
                    Ok(r) => encode(&AppendReply::from(r)).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            },
            Kind::SnapshotFile => {
                let received = self.receive_snapshot(stream, &body).await;
                let why = match &received {
                    Ok(Ok(_)) => None,
                    Ok(Err(refusal)) => Some(refusal.clone()),
                    Err(e) => Some(e.to_string()),
                };
                if let Some(why) = why {
                    warn!("cluster: this server did not get its copy of the game's data: {why}");
                }
                // A transfer that broke off ends the connection: what comes
                // next on it may be the rest of a frame
                received?
            }
            Kind::Join => match decode::<JoinRequest>(&body) {
                Ok(request) => encode(&self.handle_join(request).await).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            Kind::Address => match decode::<AddressRequest>(&body) {
                Ok(request) => {
                    encode(&self.handle_address(request).await).map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            },
            Kind::Status => encode(&self.status()).map_err(|e| e.to_string()),
            Kind::Remove => match decode::<RemoveRequest>(&body) {
                Ok(request) => {
                    encode(&self.handle_remove(request).await).map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            },
            Kind::TransferLeader => match decode::<TransferLeaderRequest<TypeConfig>>(&body) {
                Ok(rpc) => match self.raft.handle_transfer_leader(rpc).await {
                    Ok(r) => encode(&r).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            },
            Kind::LoadMudlib => match decode::<LoadMudlibRequest>(&body) {
                Ok(request) => {
                    encode(&self.handle_load_mudlib(request).await).map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            },
            Kind::SetLevel => match decode::<SetLevelRequest>(&body) {
                Ok(request) => {
                    let reply = match (self.not_leader(), self.level.get()) {
                        (Some(leader), _) => LeaderReply::NotLeader { leader },
                        (None, None) => LeaderReply::Refused("not serving yet".to_string()),
                        (None, Some(hook)) => match hook(request).await {
                            Ok(()) => LeaderReply::Done,
                            Err(e) => LeaderReply::Refused(e),
                        },
                    };
                    encode(&reply).map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            },
            Kind::Http => match (decode::<HttpRequest>(&body), self.http.get()) {
                (Ok(request), Some(hook)) => {
                    encode(&hook(request).await).map_err(|e| e.to_string())
                }
                (Err(e), _) => Err(e.to_string()),
                (_, None) => Err("this node is not serving yet".to_string()),
            },
            Kind::Hello | Kind::SnapshotChunk | Kind::GameOpen => {
                Err(format!("unexpected {:?}", kind))
            }
        };
        match reply {
            Ok(body) => write_frame(stream, 0, &body).await,
            Err(e) => write_frame(stream, 1, e.as_bytes()).await,
        }
    }

    async fn receive_snapshot<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        header: &[u8],
    ) -> io::Result<Result<Vec<u8>, String>> {
        let header: SnapshotHeader = decode(header)?;
        let Ok(_one) = self.receiving_snapshot.try_lock() else {
            return Ok(Err("already receiving a snapshot".to_string()));
        };
        // Refused here, before Raft counts on it
        if header.schema_version != crate::db::SCHEMA_VERSION {
            return Ok(Err(format!(
                "this node has schema version {}, not {}",
                crate::db::SCHEMA_VERSION,
                header.schema_version
            )));
        }
        let file = self.snapshots.receive()?;
        receive_file(stream, &file.path(), header.len).await?;
        let snapshot = SnapshotOf::<TypeConfig, SnapshotData> {
            meta: header.meta,
            snapshot: SnapshotData::Received(file),
        };
        Ok(
            match self.raft.install_full_snapshot(header.vote, snapshot).await {
                Ok(r) => encode(&r).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
        )
    }
}

/// Write the chunks of a snapshot of `len` bytes to a new file at `path`
async fn receive_file<S: AsyncRead + Unpin>(
    stream: &mut S,
    path: &Path,
    len: u64,
) -> io::Result<()> {
    let invalid = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidData, why));
    let mut file = tokio::fs::File::create_new(path).await?;
    let mut received = 0;
    loop {
        let (tag, chunk) = tokio::time::timeout(SNAPSHOT_STALL, read_frame(stream, SNAPSHOT_CHUNK))
            .await
            .map_err(|_| stalled())??;
        if tag != Kind::SnapshotChunk as u8 {
            return invalid("expected a snapshot chunk");
        }
        if chunk.is_empty() {
            break;
        }
        received += chunk.len() as u64;
        if received > len {
            return invalid("snapshot longer than announced");
        }
        file.write_all(&chunk).await?;
    }
    if received != len {
        return invalid("snapshot shorter than announced");
    }
    file.flush().await
}

/// Serve the cluster port until the listener fails
pub async fn serve(
    listener: TcpListener,
    security: Arc<ClusterSecurity>,
    service: Arc<ClusterService>,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(security.server.clone());
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                warn!("cluster: accept failed: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let security = security.clone();
        let service = service.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_connection(tcp, acceptor, &security, &service).await {
                debug!("cluster: connection from {} closed: {}", peer, e);
            }
        });
    }
}

/// Why not to talk to a node with this schema version. The log is SQL: on
/// other tables it does something else, or fails.
fn schema_refusal(theirs: Option<i64>) -> Option<String> {
    let ours = crate::db::SCHEMA_VERSION;
    let theirs = theirs.filter(|theirs| *theirs != ours)?;
    Some(format!(
        "schema version {} here, {} there: run the same version of mudd on every node",
        ours, theirs
    ))
}

/// Accept a connection: TLS, then a Hello with the secret, within a time
/// limit; nothing else before that
async fn receive_hello(
    tcp: TcpStream,
    acceptor: tokio_rustls::TlsAcceptor,
    security: &ClusterSecurity,
) -> io::Result<(tokio_rustls::server::TlsStream<TcpStream>, Hello)> {
    tcp.set_nodelay(true)?;
    let greeted = async {
        let mut stream = acceptor.accept(tcp).await?;
        let (tag, body) = read_frame(&mut stream, 4096).await?;
        if tag != Kind::Hello as u8 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no hello"));
        }
        let hello: Hello = decode(&body)?;
        if same_secret(&hello.secret, &security.secret) {
            return Ok((stream, hello));
        }
        let _ = write_frame(&mut stream, 1, b"cluster authentication failed").await;
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "another secret",
        ))
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, greeted)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake timed out"))?
}

/// Most connections greeted at a time (one that says nothing holds its place
/// until the handshake limit, and must not keep out the others)
const MAX_GREETED: usize = 1024;

/// Answer everybody who calls that this node is not in a cluster yet, until
/// `pick` finds what it wants: in a caller's Hello, or in why there is none
async fn greet<T>(
    listener: &TcpListener,
    security: &ClusterSecurity,
    answer: &str,
    pick: impl Fn(io::Result<Hello>) -> Option<T>,
) -> T {
    let acceptor = tokio_rustls::TlsAcceptor::from(security.server.clone());
    let greet_one = async |tcp| match receive_hello(tcp, acceptor.clone(), security).await {
        Ok((mut stream, hello)) => {
            let _ = write_frame(&mut stream, 1, answer.as_bytes()).await;
            pick(Ok(hello))
        }
        Err(e) => pick(Err(e)),
    };
    let mut greeted = FuturesUnordered::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if greeted.len() < MAX_GREETED => match accepted {
                Ok((tcp, _)) => greeted.push(greet_one(tcp)),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(picked) = greeted.next() => if let Some(picked) = picked {
                return picked;
            },
        }
    }
}

/// Who takes this node for one of its cluster
pub(super) enum Caller {
    /// A node that can be called back at this address
    Member(String),
    /// One whose cluster has another secret
    Stranger,
}

/// Whether a caller is a node whose cluster has another secret: it said so,
/// or it left because of this node's key, as `keys::ThatKey` makes it do.
/// Other callers (a port scanner, say) say nothing about a cluster.
fn has_another_secret(e: &io::Error) -> bool {
    let tls = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>());
    e.kind() == io::ErrorKind::PermissionDenied
        || matches!(tls, Some(rustls::Error::AlertReceived(alert)) if *alert == keys::NOT_THAT_KEY)
}

/// Listen for a cluster that already has a node at this address, before
/// founding one: a leader calls at every member several times a second.
/// `own` is the id of this node's cluster.
pub(super) async fn called_by_cluster(
    listener: &TcpListener,
    security: &ClusterSecurity,
    own: Option<&str>,
    limit: Duration,
) -> Option<Caller> {
    let of_another_cluster = |hello: io::Result<Hello>| match hello {
        Ok(hello) => {
            super::identity::refusal(own, hello.cluster_id.as_deref())?;
            hello.advertise.map(Caller::Member)
        }
        Err(e) => has_another_secret(&e).then_some(Caller::Stranger),
    };
    let answer = starting("new");
    let called = greet(listener, security, &answer, of_another_cluster);
    tokio::time::timeout(limit, called).await.ok()
}

/// While joining: show those who call that this is the node with this proof
pub(super) async fn show_proof(
    listener: &TcpListener,
    security: &ClusterSecurity,
    proof: &str,
) -> std::convert::Infallible {
    greet(listener, security, &starting(proof), |_| None).await
}

async fn serve_connection(
    tcp: TcpStream,
    acceptor: tokio_rustls::TlsAcceptor,
    security: &ClusterSecurity,
    service: &Arc<ClusterService>,
) -> io::Result<()> {
    let (mut stream, hello) = receive_hello(tcp, acceptor, security).await?;
    let ours = security.cluster_id();
    let foreign = super::identity::refusal(ours.as_deref(), hello.cluster_id.as_deref());
    if let Some(why) = &foreign {
        service.note_mistaken(why);
    }
    let refusal = foreign
        .or_else(|| schema_refusal(hello.schema_version))
        .or_else(|| service.not_for(hello.for_node));
    if let Some(refusal) = refusal {
        write_frame(&mut stream, 1, refusal.as_bytes()).await?;
        return Err(io::Error::new(io::ErrorKind::InvalidData, refusal));
    }
    write_frame(&mut stream, 0, &encode(&())?).await?;
    loop {
        let (tag, body) = read_frame(&mut stream, MAX_FRAME).await?;
        let Some(kind) = Kind::from_u8(tag) else {
            write_frame(&mut stream, 1, b"unknown request").await?;
            continue;
        };
        if kind == Kind::GameOpen {
            // The connection now belongs to this game session
            let open: GameOpen = decode(&body)?;
            let Some(hook) = service.game.get().cloned() else {
                let _ = write_frame(&mut stream, GAME_END, b"this node is not serving yet").await;
                return Ok(());
            };
            hook(open, GameStream::new(stream)).await;
            return Ok(());
        }
        service.handle(&mut stream, kind, body).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nodes on different versions talk to each other during a rolling
    /// upgrade: these bytes must never change
    #[test]
    fn append_reply_wire_format_is_stable() {
        let vote: VoteOf<TypeConfig> = openraft::Vote::new(7, 3);
        let higher_vote =
            r#"{"HigherVote":{"leader_id":{"term":7,"node_id":3},"committed":false}}"#;
        let cases = [
            (AppendReply::Success, r#""Success""#),
            (AppendReply::Conflict, r#""Conflict""#),
            (AppendReply::HigherVote(vote), higher_vote),
        ];

        for (reply, wire) in cases {
            let encoded = String::from_utf8(encode(&reply).unwrap()).unwrap();
            assert_eq!(encoded, wire);
            assert_eq!(decode::<AppendReply>(wire.as_bytes()).unwrap(), reply);
        }
    }

    /// A peer that stopped reading makes sends give up part-way. What it
    /// reads later must still be whole frames, with the end as the last:
    /// taken for a lost connection, a kicked player would be reconnected.
    #[tokio::test]
    async fn a_stalled_peer_still_learns_that_the_session_ended() {
        let (near, mut far) = tokio::io::duplex(64);
        let mut stream = GameStream::new(near);
        let text = "x".repeat(1000);
        let give_up = std::time::Duration::from_millis(50);
        while tokio::time::timeout(give_up, stream.send(&text))
            .await
            .is_ok()
        {}
        let _ = tokio::time::timeout(give_up, stream.end("kicked")).await;
        drop(stream);

        let mut last = None;
        while let Ok((tag, body)) = read_frame(&mut far, MAX_FRAME).await {
            if tag == GAME_TEXT {
                assert_eq!(body, text.as_bytes(), "a whole frame");
            }
            last = Some((tag, body));
        }
        assert_eq!(last, Some((GAME_END, b"kicked".to_vec())));
    }

    #[test]
    fn append_reply_takes_log_positions_from_the_request() {
        let log_id = |index| {
            let leader = openraft::impls::leader_id_adv::LeaderId {
                term: 1,
                node_id: 1,
            };
            LogIdOf::<TypeConfig>::new(leader, index)
        };
        let (prev, last) = (Some(log_id(3)), Some(log_id(5)));
        let conflict = AppendError::Conflict {
            log_id: log_id(3),
            hint: None,
        };

        let convert = |reply: AppendReply| reply.into_append_result(prev, last);
        assert_eq!(convert(AppendReply::Success), Ok(Ok(last)));
        assert_eq!(convert(AppendReply::Conflict), Ok(Err(conflict)));

        // A nonsensical reply is an error, never a panic
        assert!(
            AppendReply::Conflict
                .into_append_result(None, last)
                .is_err()
        );
    }

    /// Nodes with other tables are refused, whoever calls; tools, which have
    /// no tables, are not
    #[test]
    fn test_nodes_of_another_schema_are_refused() {
        let ours = crate::db::SCHEMA_VERSION;
        assert_eq!(schema_refusal(None), None);
        assert_eq!(schema_refusal(Some(ours)), None);
        for theirs in [ours - 1, ours + 1] {
            let why = schema_refusal(Some(theirs)).expect("refused");
            assert!(why.contains("schema version"), "{}", why);
        }
        let old: Hello = decode(br#"{"secret":[1,2]}"#).unwrap();
        assert_eq!(old.schema_version, None, "0.6.0 sends none");
    }

    #[test]
    fn test_same_secret() {
        assert!(same_secret(b"0123456789abcdef", b"0123456789abcdef"));
        assert!(!same_secret(b"0123456789abcdef", b"0123456789abcdeX"));
        assert!(!same_secret(b"0123456789abcdef", b"0123456789abcde"));
        assert!(!same_secret(b"", b"x"));
    }

    #[tokio::test]
    async fn test_frames_round_trip_and_limit() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        write_frame(&mut a, 7, b"hello").await.unwrap();
        let (tag, body) = read_frame(&mut b, 16).await.unwrap();
        assert_eq!((tag, body.as_slice()), (7, &b"hello"[..]));
        write_frame(&mut a, 7, &[0u8; 32]).await.unwrap();
        assert!(read_frame(&mut b, 16).await.is_err(), "over the limit");
    }
}
