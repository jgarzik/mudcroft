//! Raft storage on SQLite (openraft v2 storage traits)
//!
//! - [`LogStore`]: the log (`raft_log`), the vote (`raft_vote`) and the last
//!   purged log id (`raft_meta` `last_purged`).
//! - [`StateMachine`]: applies committed SQL requests to the game tables and
//!   records its position (`raft_meta` `last_applied`, `last_membership`) in
//!   the same transaction, so every entry is applied exactly once even across
//!   a crash.
//!
//! Both share one pool. Snapshots are in [`super::snapshot`].

use std::collections::BTreeMap;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{Stream, TryStreamExt};
use openraft::alias::{EntryOf, LogIdOf, MembershipOf, SnapshotOf, StoredMembershipOf, VoteOf};
use openraft::impls::leader_id_adv::LeaderId;
use openraft::storage::{EntryResponder, IOFlushed, RaftLogStorage, RaftStateMachine};
use openraft::{EntryPayload, LogState, OptionalSend, RaftLogReader, RaftSnapshotBuilder};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, RwLock, watch};
use tracing::{debug, error};

use super::snapshot::{SnapshotData, SnapshotMeta, SnapshotSource};
use super::types::{Request, Response, TypeConfig};

type LogId = LogIdOf<TypeConfig>;
type Vote = VoteOf<TypeConfig>;
type Entry = EntryOf<TypeConfig>;
type Membership = MembershipOf<TypeConfig>;
type StoredMembership = StoredMembershipOf<TypeConfig>;
type Snapshot = SnapshotOf<TypeConfig, SnapshotData>;

/// The database pool, shared by the log store and the state machine
pub type SharedPool = Arc<RwLock<SqlitePool>>;

/// A log id from its stored parts: (term, leader node, index)
fn log_id(term: i64, leader_node: i64, index: i64) -> LogId {
    LogId::new(
        LeaderId {
            term: term as u64,
            node_id: leader_node as u64,
        },
        index as u64,
    )
}

/// This node's id, recorded when it was created or joined a cluster
/// (`raft_meta` belongs to this node and never travels in a snapshot)
pub async fn read_node_id(pool: &SqlitePool) -> io::Result<Option<super::types::NodeId>> {
    match read_meta(pool, "node_id").await? {
        Some(json) => serde_json::from_str(&json).map_err(io::Error::other),
        None => Ok(None),
    }
}

/// Whether this node has any Raft state yet (a vote, log entries, or an
/// applied position): a node that was given an id but crashed before any
/// of these must join again rather than start a cluster of its own
pub async fn has_raft_state(pool: &SqlitePool) -> io::Result<bool> {
    let vote: Option<i64> = sqlx::query_scalar("SELECT 1 FROM raft_vote LIMIT 1")
        .fetch_optional(pool)
        .await
        .map_err(io::Error::other)?;
    let log: Option<i64> = sqlx::query_scalar("SELECT 1 FROM raft_log LIMIT 1")
        .fetch_optional(pool)
        .await
        .map_err(io::Error::other)?;
    Ok(vote.is_some() || log.is_some() || read_meta(pool, "last_applied").await?.is_some())
}

/// Whether the tables hold what a cluster saved: this node has applied
/// something, or received a copy
pub(super) async fn has_applied(pool: &SqlitePool) -> io::Result<bool> {
    Ok(read_meta(pool, "last_applied").await?.is_some())
}

/// Make a stopped node the only member of a new cluster, under its id and
/// with everything it has: the tables, and the log, whose entries may all
/// have been saved by a majority. To Raft it is as if the members had agreed
/// on it last. Returns the node's id.
pub(crate) async fn make_sole_member(pool: &SqlitePool) -> anyhow::Result<u64> {
    let known = (read_node_id(pool).await?, read_membership(pool).await?);
    let (Some(node_id), Some(members)) = known else {
        anyhow::bail!("this database was never used by a cluster");
    };
    if members.nodes().count() <= 1 {
        anyhow::bail!("this node is already the only member of its cluster");
    }
    let applied: Option<LogId> = match read_meta(pool, "last_applied").await? {
        Some(json) => serde_json::from_str(&json)?,
        None => None,
    };
    let Some(applied) = applied else {
        anyhow::bail!("this node never got the cluster's data");
    };

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let logged: Option<(i64, i64)> =
        sqlx::query_as("SELECT log_index, term FROM raft_log ORDER BY log_index DESC LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?;
    let voted: Option<i64> = sqlx::query_scalar("SELECT term FROM raft_vote")
        .fetch_optional(&mut *tx)
        .await?;
    let (mut index, mut term) = logged.unwrap_or((-1, 0));
    if index <= applied.index as i64 {
        // (the log may end before a copy of the tables that came later)
        delete_through(&mut tx, applied).await?;
        index = applied.index as i64;
    }
    term = term
        .max(applied.leader_id.term as i64)
        .max(voted.unwrap_or(0));

    // In a term of its own, which no other node can have led, and already
    // elected: one node alone holds no elections, it goes on leading
    let node = members.get_node(&node_id).cloned().unwrap_or_default();
    let alone = Membership::new(vec![[node_id].into()], BTreeMap::from([(node_id, node)]))?;
    sqlx::query(
        "INSERT INTO raft_log (log_index, term, leader_node, entry_type, payload)
         VALUES (?, ?, ?, 'membership', ?)",
    )
    .bind(index + 1)
    .bind(term + 1)
    .bind(node_id as i64)
    .bind(serde_json::to_string(&alone)?)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT OR REPLACE INTO raft_vote (id, term, node_id, committed) VALUES (1, ?, ?, 1)",
    )
    .bind(term + 1)
    .bind(node_id as i64)
    .execute(&mut *tx)
    .await?;
    let (sql, params) = super::identity::another_id();
    bind_params(
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str())),
        &sql,
        &params,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(node_id)
}

/// The latest membership this node knows: in its log, or as last applied
pub(crate) async fn read_membership(pool: &SqlitePool) -> io::Result<Option<Membership>> {
    let logged: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM raft_log WHERE entry_type = 'membership'
         ORDER BY log_index DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(io::Error::other)?;
    if let Some(json) = logged {
        return serde_json::from_str(&json).map_err(io::Error::other);
    }
    let Some(json) = read_meta(pool, "last_membership").await? else {
        return Ok(None);
    };
    let applied: StoredMembership = serde_json::from_str(&json).map_err(io::Error::other)?;
    let known = applied.nodes().next().is_some();
    Ok(known.then(|| applied.membership().clone()))
}

/// Record this node's id
pub async fn write_node_id(pool: &SqlitePool, node_id: super::types::NodeId) -> io::Result<()> {
    let mut conn = pool.acquire().await.map_err(io::Error::other)?;
    write_meta(&mut conn, "node_id", &node_id).await
}

/// One durable commit per write (as in the sister project roodb): the Raft
/// log append syncs (the connection's default `synchronous = FULL`), and
/// applying it does not (`NORMAL`: in WAL mode a commit is then not synced
/// until a later sync or checkpoint). Nothing is lost: an apply that a crash
/// rolls back takes its `last_applied` with it (same transaction), so the
/// entry is applied again from the log, exactly once. The log is purged only
/// up to a snapshot, and building one first forces a sync (`durable_fence`).
async fn relaxed_sync(conn: &mut SqliteConnection) -> io::Result<()> {
    sqlx::query("PRAGMA synchronous = NORMAL")
        .execute(&mut *conn)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

/// A pooled connection set to `synchronous = NORMAL`. It goes back to the
/// pool only through `restore` (back to FULL); dropped any other way (an
/// error, or the future cancelled) it is detached and closed, so no log
/// append can ever run on it unsynced.
struct RelaxedConn {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Sqlite>>,
}

impl RelaxedConn {
    async fn acquire(pool: &SqlitePool) -> io::Result<Self> {
        let mut conn = pool.acquire().await.map_err(io::Error::other)?;
        relaxed_sync(&mut conn).await?;
        Ok(Self { conn: Some(conn) })
    }

    fn conn(&mut self) -> &mut SqliteConnection {
        self.conn
            .as_mut()
            .expect("connection present until restore")
    }

    /// Back to FULL, then back to the pool
    async fn restore(mut self) -> io::Result<()> {
        let mut conn = self.conn.take().expect("connection present until restore");
        match full_sync(&mut conn).await {
            Ok(()) => Ok(()),
            Err(e) => {
                conn.detach();
                Err(e)
            }
        }
    }
}

impl Drop for RelaxedConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            conn.detach();
        }
    }
}

/// Back to the pool's default before the connection is returned
async fn full_sync(conn: &mut SqliteConnection) -> io::Result<()> {
    sqlx::query("PRAGMA synchronous = FULL")
        .execute(&mut *conn)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

pub(super) async fn read_meta(pool: &SqlitePool, key: &str) -> io::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM raft_meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(io::Error::other)
}

pub(super) async fn write_meta(
    conn: &mut SqliteConnection,
    key: &str,
    value: &impl Serialize,
) -> io::Result<()> {
    let json = serde_json::to_string(value).map_err(io::Error::other)?;
    sqlx::query("INSERT OR REPLACE INTO raft_meta (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(json)
        .execute(conn)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Log store
// ---------------------------------------------------------------------------

/// The Raft log, vote and purge point
#[derive(Clone)]
pub struct LogStore {
    pool: SharedPool,
    /// Purged as far as Raft is concerned, and not yet in the table
    unpurged: Arc<Mutex<Option<LogId>>>,
}

impl LogStore {
    /// A log store over the raft tables (created by mudd_init)
    pub fn new(pool: SharedPool) -> Self {
        Self {
            pool,
            unpurged: Arc::default(),
        }
    }

    /// Delete what Raft has purged
    async fn flush_purge(&self) -> io::Result<()> {
        let mut unpurged = self.unpurged.lock().await;
        let Some(log_id) = *unpurged else {
            return Ok(());
        };
        let pool = self.pool.read().await;
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(io::Error::other)?;
        delete_through(&mut tx, log_id).await?;
        tx.commit().await.map_err(io::Error::other)?;
        *unpurged = None;
        Ok(())
    }

    fn row_to_entry(
        index: i64,
        term: i64,
        leader_node: i64,
        entry_type: &str,
        payload: Option<&str>,
    ) -> io::Result<Entry> {
        let payload = match entry_type {
            "blank" => EntryPayload::Blank,
            "normal" => EntryPayload::Normal(
                serde_json::from_str(payload.unwrap_or("{}")).map_err(io::Error::other)?,
            ),
            "membership" => EntryPayload::Membership(
                serde_json::from_str(payload.unwrap_or("{}")).map_err(io::Error::other)?,
            ),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown entry type: {}", other),
                ));
            }
        };
        Ok(Entry {
            log_id: log_id(term, leader_node, index),
            payload,
        })
    }
}

impl RaftLogReader<TypeConfig> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + std::fmt::Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> io::Result<Vec<Entry>> {
        let start = match range.start_bound() {
            Bound::Included(&n) => n as i64,
            Bound::Excluded(&n) => (n + 1) as i64,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&n) => (n + 1) as i64,
            Bound::Excluded(&n) => n as i64,
            Bound::Unbounded => i64::MAX,
        };

        let pool = self.pool.read().await;
        let rows: Vec<(i64, i64, i64, String, Option<String>)> = sqlx::query_as(
            "SELECT log_index, term, leader_node, entry_type, payload FROM raft_log
             WHERE log_index >= ? AND log_index < ? ORDER BY log_index",
        )
        .bind(start)
        .bind(end)
        .fetch_all(&*pool)
        .await
        .map_err(io::Error::other)?;

        rows.into_iter()
            .map(|(index, term, leader, etype, payload)| {
                Self::row_to_entry(index, term, leader, &etype, payload.as_deref())
            })
            .collect()
    }

    /// As many entries from `start` as fit [`MAX_LOG_READ`], at least one
    async fn limited_get_log_entries(&mut self, start: u64, end: u64) -> io::Result<Vec<Entry>> {
        let end = {
            let pool = self.pool.read().await;
            let fits: Option<i64> = sqlx::query_scalar(
                "SELECT MAX(log_index) FROM
                   (SELECT log_index, SUM(COALESCE(OCTET_LENGTH(payload), 0))
                                      OVER (ORDER BY log_index) AS total
                    FROM raft_log WHERE log_index >= ? AND log_index < ?)
                 WHERE total <= ?",
            )
            .bind(start as i64)
            .bind(end as i64)
            .bind(MAX_LOG_READ as i64)
            .fetch_one(&*pool)
            .await
            .map_err(io::Error::other)?;
            fits.map_or(start, |last| last as u64) + 1
        };
        self.try_get_log_entries(start..end).await
    }

    async fn read_vote(&mut self) -> io::Result<Option<Vote>> {
        let pool = self.pool.read().await;
        let row: Option<(i64, Option<i64>, i64)> =
            sqlx::query_as("SELECT term, node_id, committed FROM raft_vote WHERE id = 1")
                .fetch_optional(&*pool)
                .await
                .map_err(io::Error::other)?;
        Ok(row.map(|(term, node_id, committed)| Vote {
            leader_id: LeaderId {
                term: term as u64,
                node_id: node_id.unwrap_or(0) as u64,
            },
            committed: committed != 0,
        }))
    }
}

impl RaftLogStorage<TypeConfig> for LogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> io::Result<LogState<TypeConfig>> {
        self.flush_purge().await?;
        let pool = self.pool.read().await;
        let last_purged: Option<LogId> = match read_meta(&pool, "last_purged").await? {
            Some(json) => serde_json::from_str(&json).map_err(io::Error::other)?,
            None => None,
        };
        let last_log: Option<(i64, i64, i64)> = sqlx::query_as(
            "SELECT log_index, term, leader_node FROM raft_log ORDER BY log_index DESC LIMIT 1",
        )
        .fetch_optional(&*pool)
        .await
        .map_err(io::Error::other)?;

        // An empty log after purging still has a last log id: the purged one
        let last_log_id = last_log
            .map(|(index, term, leader)| log_id(term, leader, index))
            .or(last_purged);

        Ok(LogState {
            last_purged_log_id: last_purged,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    /// Recorded without forcing a sync: openraft only needs a lower bound
    /// (the next log append's sync carries it)
    async fn save_committed(&mut self, committed: Option<LogId>) -> io::Result<()> {
        let pool = self.pool.read().await;
        let mut conn = RelaxedConn::acquire(&pool).await?;
        write_meta(conn.conn(), "committed", &committed).await?;
        conn.restore().await
    }

    async fn read_committed(&mut self) -> io::Result<Option<LogId>> {
        let pool = self.pool.read().await;
        match read_meta(&pool, "committed").await? {
            Some(json) => serde_json::from_str(&json).map_err(io::Error::other),
            None => Ok(None),
        }
    }

    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let pool = self.pool.read().await;
        sqlx::query(
            "INSERT OR REPLACE INTO raft_vote (id, term, node_id, committed) VALUES (1, ?, ?, ?)",
        )
        .bind(vote.leader_id.term as i64)
        .bind(vote.leader_id.node_id as i64)
        .bind(vote.committed as i64)
        .execute(&*pool)
        .await
        .map_err(io::Error::other)?;
        Ok(())
    }

    async fn append<I>(&mut self, entries: I, callback: IOFlushed<TypeConfig>) -> io::Result<()>
    where
        I: IntoIterator<Item = Entry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        // openraft hands over every entry it has ready at once (concurrent
        // client writes batched together): one transaction for all of them,
        // and for a purge that waits: entries after it must not be there
        // without it, or the log would have a hole
        let mut unpurged = self.unpurged.lock().await;
        let pool = self.pool.read().await;
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(io::Error::other)?;
        if let Some(log_id) = *unpurged {
            delete_through(&mut tx, log_id).await?;
        }
        for entry in entries {
            let (entry_type, payload) = match &entry.payload {
                EntryPayload::Blank => ("blank", None),
                EntryPayload::Normal(req) => (
                    "normal",
                    Some(serde_json::to_string(req).map_err(io::Error::other)?),
                ),
                EntryPayload::Membership(m) => (
                    "membership",
                    Some(serde_json::to_string(m).map_err(io::Error::other)?),
                ),
            };
            sqlx::query(
                "INSERT OR REPLACE INTO raft_log (log_index, term, leader_node, entry_type, payload)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(entry.log_id.index as i64)
            .bind(entry.log_id.leader_id.term as i64)
            .bind(entry.log_id.leader_id.node_id as i64)
            .bind(entry_type)
            .bind(payload)
            .execute(&mut *tx)
            .await
            .map_err(io::Error::other)?;
        }
        tx.commit().await.map_err(io::Error::other)?;
        *unpurged = None;
        callback.io_completed(Ok(()));
        Ok(())
    }

    async fn truncate_after(&mut self, last_log_id: Option<LogId>) -> io::Result<()> {
        let keep_through = last_log_id.map(|id| id.index as i64).unwrap_or(-1);
        let pool = self.pool.read().await;
        sqlx::query("DELETE FROM raft_log WHERE log_index > ?")
            .bind(keep_through)
            .execute(&*pool)
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Raft's core waits for this, and must not wait for a run that is
    /// writing: then it is done afterwards
    async fn purge(&mut self, log_id: LogId) -> io::Result<()> {
        *self.unpurged.lock().await = Some(log_id);
        if let Some(_turn) = crate::db::run::try_write_turn() {
            return self.flush_purge().await;
        }
        let store = self.clone();
        tokio::spawn(async move {
            let purged = match crate::db::run::write_turn().await {
                Ok(_turn) => store.flush_purge().await,
                Err(e) => Err(io::Error::other(e)),
            };
            if let Err(e) = purged {
                error!("purging the log through {}: {}", log_id, e);
            }
        });
        Ok(())
    }
}

/// Delete the log through an entry, and record that it was purged
async fn delete_through(conn: &mut SqliteConnection, log_id: LogId) -> io::Result<()> {
    sqlx::query("DELETE FROM raft_log WHERE log_index <= ?")
        .bind(log_id.index as i64)
        .execute(&mut *conn)
        .await
        .map_err(io::Error::other)?;
    write_meta(conn, "last_purged", &Some(log_id)).await
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

/// Most log data read at once (an entry larger than this is read alone)
const MAX_LOG_READ: usize = 8 * 1024 * 1024;

struct SmState {
    last_applied: Option<LogId>,
    membership: StoredMembership,
    /// The latest snapshot: the log may be purged through it
    snapshot: Option<SnapshotMeta>,
}

/// Applies committed SQL requests to the database
#[derive(Clone)]
pub struct StateMachine {
    pool: SharedPool,
    source: SnapshotSource,
    state: Arc<RwLock<SmState>>,
    world_changes: watch::Sender<()>,
}

impl StateMachine {
    /// A state machine resuming from the position recorded in `raft_meta`
    pub async fn new(pool: SharedPool, db_path: Option<String>) -> io::Result<Self> {
        let (last_applied, membership) = {
            let p = pool.read().await;
            let last_applied: Option<LogId> = match read_meta(&p, "last_applied").await? {
                Some(json) => serde_json::from_str(&json).map_err(io::Error::other)?,
                None => None,
            };
            // Without the persisted membership a restarted node has no
            // voters and can never elect a leader
            let membership: StoredMembership = match read_meta(&p, "last_membership").await? {
                Some(json) => serde_json::from_str(&json).map_err(io::Error::other)?,
                None => StoredMembership::default(),
            };
            (last_applied, membership)
        };
        Ok(Self {
            source: SnapshotSource::new(pool.clone(), db_path.map(Into::into)),
            pool,
            state: Arc::new(RwLock::new(SmState {
                last_applied,
                membership,
                snapshot: None,
            })),
            world_changes: watch::Sender::new(()),
        })
    }

    /// Where this node's snapshots come from and received ones go
    pub fn snapshots(&self) -> &SnapshotSource {
        &self.source
    }

    pub(crate) fn world_changes(&self) -> watch::Receiver<()> {
        self.world_changes.subscribe()
    }

    fn snapshot_at(&self, meta: SnapshotMeta) -> Snapshot {
        Snapshot {
            meta,
            snapshot: SnapshotData::Own(self.source.clone()),
        }
    }

    /// Apply one request's statements inside a savepoint: all or nothing.
    /// A failing statement rolls back only this request; an error is
    /// returned only if the transaction itself is broken.
    async fn apply_request(conn: &mut SqliteConnection, request: &Request) -> io::Result<Response> {
        sqlx::query("SAVEPOINT entry")
            .execute(&mut *conn)
            .await
            .map_err(io::Error::other)?;
        let mut rows = 0;
        for statement in &request.statements {
            debug!("Executing SQL: {}", statement.sql);
            // Requests are built only from SQL literals in this crate, with
            // every value bound as a parameter (see RaftWriter::execute)
            let query = sqlx::query(sqlx::AssertSqlSafe(statement.sql.as_str()));
            match bind_params(query, &statement.sql, &statement.params)
                .execute(&mut *conn)
                .await
            {
                Ok(result) => rows += result.rows_affected(),
                // Never passed over: the other nodes carry it out
                Err(e) if is_node_failure(&e) => return Err(io::Error::other(e)),
                Err(e) => {
                    // A constraint refusing a write (e.g. credits' balance
                    // CHECK on an overdraft) is an expected outcome
                    let message = e.to_string();
                    if message.contains("CHECK constraint failed")
                        || message.contains("credits holder does not exist")
                    {
                        debug!("request refused by a constraint (rolled back): {}", message);
                    } else {
                        error!("SQL execution failed (rolling back the request): {}", e);
                    }
                    sqlx::query("ROLLBACK TO entry")
                        .execute(&mut *conn)
                        .await
                        .map_err(io::Error::other)?;
                    sqlx::query("RELEASE entry")
                        .execute(&mut *conn)
                        .await
                        .map_err(io::Error::other)?;
                    return Ok(Response::error(e.to_string()));
                }
            }
        }
        sqlx::query("RELEASE entry")
            .execute(&mut *conn)
            .await
            .map_err(io::Error::other)?;
        Ok(Response::ok(rows))
    }
}

/// Whether an error is this node's (its disk, its memory), not the
/// statement's: on every node, a statement must have the same outcome
fn is_node_failure(e: &sqlx::Error) -> bool {
    // SQLITE_PERM, BUSY, LOCKED, NOMEM, READONLY, INTERRUPT, IOERR, CORRUPT,
    // FULL, CANTOPEN, PROTOCOL, NOLFS and NOTADB
    const NODE_FAILURES: [i32; 13] = [3, 5, 6, 7, 8, 9, 10, 11, 13, 14, 15, 22, 26];
    match e {
        // (the low byte of an extended code is the primary one)
        sqlx::Error::Database(e) => e
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .is_none_or(|code| NODE_FAILURES.contains(&(code & 0xff))),
        _ => true,
    }
}

/// Bind JSON parameters to a statement. For the one table that holds binary
/// data, a string prefixed `blob:` is base64 (see `ImageStore`); anywhere
/// else it is text that somebody wrote.
pub(crate) fn bind_params<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    sql: &str,
    params: &[serde_json::Value],
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    let holds_binary = sql.contains("INTO image_store");
    for param in params {
        query = match param {
            serde_json::Value::Null => query.bind(Option::<String>::None),
            serde_json::Value::Bool(b) => query.bind(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    query.bind(i)
                } else if let Some(f) = n.as_f64() {
                    query.bind(f)
                } else {
                    query.bind(n.to_string())
                }
            }
            serde_json::Value::String(s) => {
                if let Some(b64_data) = s.strip_prefix("blob:").filter(|_| holds_binary) {
                    match BASE64.decode(b64_data) {
                        Ok(bytes) => query.bind(bytes),
                        Err(e) => {
                            error!("Failed to decode base64 blob: {}", e);
                            query.bind(s.as_str())
                        }
                    }
                } else {
                    query.bind(s.as_str())
                }
            }
            _ => query.bind(param.to_string()),
        };
    }
    query
}

impl RaftSnapshotBuilder<TypeConfig> for StateMachine {
    type SnapshotData = SnapshotData;

    async fn build_snapshot(&mut self) -> io::Result<Snapshot> {
        let meta = self.source.durable_position().await?;
        debug!("Snapshot at {:?}", meta.last_log_id);
        self.state.write().await.snapshot = Some(meta.clone());
        Ok(self.snapshot_at(meta))
    }
}

impl RaftStateMachine<TypeConfig> for StateMachine {
    type SnapshotData = SnapshotData;
    type SnapshotBuilder = Self;

    async fn applied_state(&mut self) -> io::Result<(Option<LogId>, StoredMembership)> {
        let state = self.state.read().await;
        Ok((state.last_applied, state.membership.clone()))
    }

    /// Apply everything openraft has ready as one transaction (group commit):
    /// each request in its own savepoint, plus the new position, then answer
    /// the clients once it is durable
    async fn apply<Strm>(&mut self, mut entries: Strm) -> io::Result<()>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfig>, io::Error>> + Unpin + OptionalSend,
    {
        let mut batch = Vec::new();
        while let Some(item) = entries.try_next().await? {
            batch.push(item);
        }
        if batch.is_empty() {
            return Ok(());
        }

        let (mut last_applied, mut membership) = {
            let state = self.state.read().await;
            (state.last_applied, state.membership.clone())
        };
        let mut membership_changed = false;
        let mut replies = Vec::with_capacity(batch.len());

        let pool = self.pool.read().await;
        // Not synced: the log entry already is (see relaxed_sync)
        let mut conn = RelaxedConn::acquire(&pool).await?;
        let world_changed = Arc::new(AtomicBool::new(false));
        let changed = world_changed.clone();
        conn.conn()
            .lock_handle()
            .await
            .map_err(io::Error::other)?
            .set_update_hook(move |update| {
                if matches!(
                    update.table,
                    "objects" | "online_players" | "classes" | "class_properties" | "credits"
                ) {
                    changed.store(true, Ordering::Relaxed);
                }
            });
        let applied = async {
            let mut tx = sqlx::Connection::begin_with(conn.conn(), "BEGIN IMMEDIATE")
                .await
                .map_err(io::Error::other)?;
            for (entry, responder) in batch {
                last_applied = Some(entry.log_id);
                let response = match entry.payload {
                    EntryPayload::Blank => Response::ok(0),
                    EntryPayload::Normal(request) => Self::apply_request(&mut tx, &request).await?,
                    EntryPayload::Membership(m) => {
                        membership = StoredMembership::new(Some(entry.log_id), m);
                        membership_changed = true;
                        Response::ok(0)
                    }
                };
                replies.push((responder, response));
            }
            write_meta(&mut tx, "last_applied", &last_applied).await?;
            if membership_changed {
                write_meta(&mut tx, "last_membership", &membership).await?;
            }
            tx.commit().await.map_err(io::Error::other)
        }
        .await;
        conn.conn()
            .lock_handle()
            .await
            .map_err(io::Error::other)?
            .remove_update_hook();
        // Whatever happened, the connection goes back syncing: log appends
        // use the same pool (RelaxedConn sees to it, even if cancelled)
        conn.restore().await?;
        applied?;
        if world_changed.load(Ordering::Relaxed) {
            self.world_changes.send_replace(());
        }

        // No checkpoint here: in WAL mode a committed transaction is visible
        // to every connection at once, and SQLite checkpoints on its own
        drop(pool);

        {
            let mut state = self.state.write().await;
            state.last_applied = last_applied;
            state.membership = membership;
        }
        for (responder, response) in replies {
            if let Some(responder) = responder {
                responder.send(response);
            }
        }
        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta,
        snapshot: SnapshotData,
    ) -> io::Result<()> {
        let SnapshotData::Received(file) = snapshot else {
            return Err(io::Error::other("a node cannot install its own tables"));
        };
        self.source.install(meta, &file).await?;
        let mut state = self.state.write().await;
        state.last_applied = meta.last_log_id;
        state.membership = meta.last_membership.clone();
        state.snapshot = Some(meta.clone());
        debug!("Installed snapshot at {:?}", meta.last_log_id);
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> io::Result<Option<Snapshot>> {
        let meta = self.state.read().await.snapshot.clone();
        Ok(meta.map(|meta| self.snapshot_at(meta)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_utils::test_pool;

    fn shared(pool: SqlitePool) -> SharedPool {
        Arc::new(RwLock::new(pool))
    }

    fn normal(index: u64, request: Request) -> Entry {
        Entry {
            log_id: log_id(1, 1, index as i64),
            payload: EntryPayload::Normal(request),
        }
    }

    async fn apply(sm: &mut StateMachine, entries: Vec<Entry>) {
        let stream =
            futures_util::stream::iter(entries.into_iter().map(|e| Ok::<_, io::Error>((e, None))));
        sm.apply(stream).await.unwrap();
    }

    #[tokio::test]
    async fn test_vote_persistence() {
        let mut store = LogStore::new(shared(test_pool().await));
        let vote = Vote {
            leader_id: LeaderId {
                term: 5,
                node_id: 2,
            },
            committed: true,
        };
        store.save_vote(&vote).await.unwrap();
        let loaded = store.read_vote().await.unwrap().expect("vote");
        assert_eq!(loaded.leader_id.term, 5);
        assert_eq!(loaded.leader_id.node_id, 2);
        assert!(loaded.committed);
    }

    /// A purge does not wait for a run that holds the database, and is done
    /// by the time anything is appended after it
    #[tokio::test]
    async fn test_purge_while_a_run_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.db");
        let db = crate::db::Database::new(Some(path.to_str().unwrap()));
        let pool = db.await.unwrap().pool().clone();
        let mut store = LogStore::new(shared(pool.clone()));
        let entries = (1..=3).map(|i| normal(i, Request::simple("SELECT 1")));
        store.append(entries, IOFlushed::noop()).await.unwrap();

        let turn = crate::db::run::write_turn().await.unwrap();
        let run = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let purge = store.purge(log_id(1, 1, 2));
        tokio::time::timeout(std::time::Duration::from_secs(5), purge)
            .await
            .expect("waits for the run")
            .unwrap();
        run.rollback().await.unwrap();
        let next = [normal(4, Request::simple("SELECT 1"))];
        store.append(next, IOFlushed::noop()).await.unwrap();
        drop(turn);

        let left: Vec<i64> = sqlx::query_scalar("SELECT log_index FROM raft_log ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, [3, 4]);
    }

    #[tokio::test]
    async fn test_log_append_read_truncate_purge() {
        let mut store = LogStore::new(shared(test_pool().await));
        let entries: Vec<Entry> = (1..=4)
            .map(|i| normal(i, Request::simple("SELECT 1")))
            .collect();
        store.append(entries, IOFlushed::noop()).await.unwrap();
        assert_eq!(store.try_get_log_entries(1..5).await.unwrap().len(), 4);

        store.truncate_after(Some(log_id(1, 1, 2))).await.unwrap();
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_log_id.unwrap().index, 2);

        store.purge(log_id(1, 1, 2)).await.unwrap();
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id.unwrap().index, 2);
        assert_eq!(
            state.last_log_id.unwrap().index,
            2,
            "the purged id is the last"
        );
        assert!(store.try_get_log_entries(0..10).await.unwrap().is_empty());
    }

    /// Each request is atomic: a failing one leaves no rows behind and does
    /// not disturb the others applied in the same batch, and the position
    /// covers the whole batch and survives a restart
    #[tokio::test]
    async fn test_apply_batch_is_atomic_per_request() {
        let pool = test_pool().await;
        sqlx::query("CREATE TABLE batch_t (v INTEGER NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let mut sm = StateMachine::new(shared(pool.clone()), None).await.unwrap();

        apply(
            &mut sm,
            vec![
                normal(
                    1,
                    Request::batch(vec![
                        ("INSERT INTO batch_t VALUES (1)".into(), vec![]),
                        ("INSERT INTO batch_t VALUES (2)".into(), vec![]),
                    ]),
                ),
                normal(
                    2,
                    Request::batch(vec![
                        ("INSERT INTO batch_t VALUES (3)".into(), vec![]),
                        ("INSERT INTO batch_t VALUES (NULL)".into(), vec![]),
                    ]),
                ),
                normal(3, Request::simple("INSERT INTO batch_t VALUES (4)")),
            ],
        )
        .await;

        let values: Vec<i64> = sqlx::query_scalar("SELECT v FROM batch_t ORDER BY v")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(values, vec![1, 2, 4], "the failed request left no rows");

        let mut resumed = StateMachine::new(shared(pool), None).await.unwrap();
        let (last_applied, _) = resumed.applied_state().await.unwrap();
        assert_eq!(last_applied.unwrap().index, 3);
    }

    /// A node that cannot carry out a committed request (here: its disk is
    /// full) stops. Recording the request as refused, as a constraint would
    /// be, would leave its copy different from the others' for good.
    #[tokio::test]
    async fn test_apply_stops_when_this_node_fails() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE raft_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE big (v BLOB)",
            "PRAGMA max_page_count = 10",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let mut sm = StateMachine::new(shared(pool), None).await.unwrap();
        let fill = normal(
            1,
            Request::simple("INSERT INTO big VALUES (zeroblob(1000000))"),
        );
        let entries = futures_util::stream::iter([Ok::<_, io::Error>((fill, None))]);
        assert!(sm.apply(entries).await.is_err());
        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied, None, "not passed over");
    }

    /// Text that looks like an encoded image stays text
    #[tokio::test]
    async fn test_text_is_never_taken_for_binary() {
        let pool = test_pool().await;
        sqlx::query("CREATE TABLE notes (v TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let mut sm = StateMachine::new(shared(pool.clone()), None).await.unwrap();
        let text = serde_json::json!("blob:aGVsbG8=");
        let request = Request::new("INSERT INTO notes VALUES (?)", vec![text]);
        apply(&mut sm, vec![normal(1, request)]).await;
        let (kind, v): (String, Vec<u8>) = sqlx::query_as("SELECT typeof(v), v FROM notes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            (kind.as_str(), v.as_slice()),
            ("text", &b"blob:aGVsbG8="[..])
        );
    }

    /// A number survives being written to the log and sent to other nodes
    /// bit for bit, however often
    #[test]
    fn test_numbers_are_replicated_exactly() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let value = f64::from_bits(x);
            if !value.is_finite() {
                continue;
            }
            let json = serde_json::to_string(&value).unwrap();
            let back: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(back.as_f64().unwrap().to_bits(), x, "{}", json);
        }
    }

    /// Catching up reads the log in pieces: never more at once than fits a
    /// message to another node
    #[tokio::test]
    async fn test_log_is_read_in_bounded_pieces() {
        let mut store = LogStore::new(shared(test_pool().await));
        let big = "x".repeat(MAX_LOG_READ / 2);
        let entries: Vec<Entry> = (1..=5)
            .map(|i| normal(i, Request::new("SELECT ?", vec![serde_json::json!(big)])))
            .collect();
        store.append(entries, IOFlushed::noop()).await.unwrap();
        let first = store.limited_get_log_entries(1, 6).await.unwrap();
        assert!((1..5).contains(&first.len()), "{} entries", first.len());
        assert_eq!(first[0].log_id.index, 1);
        // Even one that is too large on its own is returned
        let huge = "x".repeat(MAX_LOG_READ + 1);
        let huge = normal(6, Request::new("SELECT ?", vec![serde_json::json!(huge)]));
        store.append([huge], IOFlushed::noop()).await.unwrap();
        assert_eq!(store.limited_get_log_entries(6, 7).await.unwrap().len(), 1);
    }

    async fn seed_account(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO accounts (id, username, password_hash, access_level, created_at)
             VALUES (?, ?, 'x', 'player', '2026-01-01')",
        )
        .bind(id)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn accounts(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM accounts ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn vote_term(pool: &SqlitePool) -> Option<i64> {
        sqlx::query_scalar("SELECT term FROM raft_vote WHERE id = 1")
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    /// A snapshot carries the game tables as of its position, never the
    /// sender's Raft log or vote; installing it replaces the receiver's game
    /// tables in one step, keeps its own Raft state, and leaves the pool the
    /// application holds working
    #[tokio::test]
    async fn test_snapshot_round_trip() {
        // The leader on a database file, as in mudd (opened without a URI)
        let leader_dir = tempfile::tempdir().unwrap();
        let leader_db = leader_dir.path().join("leader.db");
        let leader_pool = crate::db::Database::new(Some(leader_db.to_str().unwrap()))
            .await
            .unwrap()
            .pool()
            .clone();
        seed_account(&leader_pool, "alice").await;
        seed_account(&leader_pool, "bob").await;
        let mut leader_log = LogStore::new(shared(leader_pool.clone()));
        leader_log.save_vote(&Vote::new(3, 1)).await.unwrap();
        let mut leader = StateMachine::new(shared(leader_pool.clone()), None)
            .await
            .unwrap();
        apply(&mut leader, vec![normal(5, Request::simple("SELECT 1"))]).await;
        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        assert_eq!(snapshot.meta.last_log_id.unwrap().index, 5);

        // A change after the snapshot is in the copy, under its own position
        let carol = "INSERT INTO accounts (id, username, password_hash, access_level, created_at)
                     VALUES ('carol', 'carol', 'x', 'player', '2026-01-01')";
        apply(&mut leader, vec![normal(6, Request::simple(carol))]).await;
        let SnapshotData::Own(source) = snapshot.snapshot else {
            panic!("a snapshot of its own tables");
        };
        let (meta, _, file) = source.copy().await.unwrap();
        assert_eq!(meta.last_log_id.unwrap().index, 6);
        // The copy went to a real file, not one named "file:..."
        let stray = std::fs::read_dir(".")
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with("file:"));
        assert!(!stray, "VACUUM INTO took the URI literally");

        // It has no Raft tables
        let snap_pool = SqlitePool::connect(&format!("sqlite:{}", file.path().display()))
            .await
            .unwrap();
        let raft_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'raft_%'",
        )
        .fetch_one(&snap_pool)
        .await
        .unwrap();
        assert_eq!(raft_tables, 0);
        snap_pool.close().await;

        let follower_pool = test_pool().await;
        seed_account(&follower_pool, "stranger").await;
        let mut follower_log = LogStore::new(shared(follower_pool.clone()));
        follower_log.save_vote(&Vote::new(9, 2)).await.unwrap();
        let app_handle = follower_pool.clone();
        let mut follower = StateMachine::new(shared(follower_pool.clone()), None)
            .await
            .unwrap();
        follower
            .install_snapshot(&meta, SnapshotData::Received(file))
            .await
            .unwrap();

        assert_eq!(accounts(&app_handle).await, vec!["alice", "bob", "carol"]);
        assert_eq!(vote_term(&follower_pool).await, Some(9), "own vote kept");
        let mut resumed = StateMachine::new(shared(follower_pool), None)
            .await
            .unwrap();
        let (last_applied, _) = resumed.applied_state().await.unwrap();
        assert_eq!(last_applied.unwrap().index, 6);
    }

    /// A snapshot from another schema version cannot be installed
    #[tokio::test]
    async fn test_install_refuses_other_schema_version() {
        let mut leader = StateMachine::new(shared(test_pool().await), None)
            .await
            .unwrap();
        apply(&mut leader, vec![normal(7, Request::simple("SELECT 1"))]).await;
        let (meta, _, file) = leader.snapshots().copy().await.unwrap();
        let other = SqlitePool::connect(&format!("sqlite:{}", file.path().display()))
            .await
            .unwrap();
        sqlx::query("PRAGMA user_version = 9999")
            .execute(&other)
            .await
            .unwrap();
        other.close().await;

        let mut follower = StateMachine::new(shared(test_pool().await), None)
            .await
            .unwrap();
        let received = SnapshotData::Received(file);
        assert!(follower.install_snapshot(&meta, received).await.is_err());
        let (last_applied, _) = follower.applied_state().await.unwrap();
        assert!(last_applied.is_none(), "nothing recorded");
    }

    /// Applying does not sync, but the connection goes back to the pool
    /// syncing (log appends share the pool), also after a failed request
    #[tokio::test]
    async fn test_apply_returns_connection_syncing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        crate::db::Database::new(Some(path.to_str().unwrap()))
            .await
            .unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let mut sm = StateMachine::new(shared(pool.clone()), None).await.unwrap();
        apply(
            &mut sm,
            vec![
                normal(1, Request::simple("SELECT 1")),
                normal(2, Request::simple("INSERT INTO no_such_table VALUES (1)")),
            ],
        )
        .await;
        let level: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(level, 2, "FULL");
    }
}
