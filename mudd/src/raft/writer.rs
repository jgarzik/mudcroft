//! RaftWriter - Central write coordinator for all database writes
//!
//! All SQLite writes must go through this coordinator to ensure
//! consensus across the cluster.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use openraft::BasicNode;
use openraft::async_runtime::WatchReceiver;
use openraft::errors::ClientWriteError;
use openraft::raft::responder::ProgressResponder;
use sqlx::SqlitePool;
use tokio::net::TcpListener;
use tracing::{debug, info};

use super::membership::{self, MembershipWatch};
use super::storage::{read_node_id, write_node_id};
use super::transport::{self, Caller, ClusterNetwork, ClusterSecurity, ClusterService};
use super::types::{LeaderId, NodeId, Request, Response};
use super::{GameRaft, create_raft_node};

/// How long a new node keeps trying to join
const JOIN_LIMIT: Duration = Duration::from_secs(120);

/// How long a write may still be answered after this node stopped leading
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// How long another node may take to become the leader at a handover
const HAND_OVER_LIMIT: Duration = Duration::from_secs(2);

/// What a node needs to be part of a cluster
pub struct ClusterSetup {
    /// TLS configuration and shared secret
    pub security: Arc<ClusterSecurity>,
    /// The bound cluster port
    pub listener: TcpListener,
    /// The address peers reach this node at (`host:port`)
    pub advertise: String,
    /// Members to join through (empty: this node is or was node 1)
    pub join: Vec<String>,
    /// How long to listen for a cluster that counts on this address, before
    /// founding one
    pub founding_wait: Duration,
}

/// Central coordinator for all database writes via Raft consensus
pub struct RaftWriter {
    raft: GameRaft,
    world_changes: tokio::sync::watch::Receiver<()>,
    node_id: NodeId,
    db_path: String,
    /// The cluster port's service and security (None for a single node)
    cluster: Option<(Arc<ClusterService>, Arc<ClusterSecurity>)>,
    /// Why Raft stopped, if it was because this node was removed
    removed: Arc<OnceLock<String>>,
}

impl RaftWriter {
    /// A node without a cluster: a one-member Raft cluster (node 1 unless
    /// the database records another id)
    pub async fn single_node(pool: SqlitePool, db_path: &str) -> Result<Self> {
        Self::start(pool, db_path, None).await
    }

    /// Start this node's Raft. Without `cluster`, a one-member cluster.
    /// With it: serve the cluster port, and either resume (the database
    /// records the node's id), join through `cluster.join` (a new, empty
    /// node), or become node 1 of a new cluster.
    pub async fn start(
        pool: SqlitePool,
        db_path: &str,
        cluster: Option<ClusterSetup>,
    ) -> Result<Self> {
        let stored = read_node_id(&pool).await?;
        let has_state = super::storage::has_raft_state(&pool).await?;
        let security = cluster.as_ref().map(|c| c.security.clone());
        let join_flag = cluster.as_ref().is_some_and(|c| !c.join.is_empty());
        // Join when new, or when an id came from a join that never got as
        // far as any Raft state (a crash right after the leader answered)
        let mut joining = join_flag && !has_state;
        if join_flag {
            refuse_to_leave_data(&pool, joining).await?;
        }
        let mut seeds = cluster.as_ref().map_or(Vec::new(), |c| c.join.clone());
        if let Some(c) = &cluster {
            c.security.introduce(&c.advertise);
            let founding = !joining && !has_state && stored.unwrap_or(1) == 1;
            let caller = match founding {
                true => called_by_cluster(c, &pool).await?,
                false => None,
            };
            if let Some(Caller::Stranger) = caller {
                bail!(
                    "servers of a cluster with another secret call at {}. If this server was one \
                     of them, get an invitation from one that runs (`mudd_admin --database <its \
                     database> invite`) and start this one with --join <invitation>",
                    c.advertise
                );
            }
            if let Some(Caller::Member(caller)) = caller {
                info!("a cluster has a node at this address: joining it again");
                refuse_to_leave_data(&pool, true)
                    .await
                    .context("a cluster has a node at this address already")?;
                joining = true;
                seeds = vec![caller];
            }
        }
        let node_id = match &cluster {
            Some(c) if joining => {
                let proof = uuid::Uuid::new_v4().to_string();
                let security = c.security.clone();
                let join =
                    membership::join_cluster(&seeds, &c.advertise, &proof, security, JOIN_LIMIT);
                tokio::select! {
                    joined = join => joined?,
                    never = transport::show_proof(&c.listener, &c.security, &proof) => match never {},
                }
            }
            _ => stored.unwrap_or(1),
        };
        if !joining && !has_state && node_id != 1 {
            bail!(
                "this node (id {}) joined a cluster but has no Raft state yet; start it with --join",
                node_id
            );
        }
        if stored != Some(node_id) {
            write_node_id(&pool, node_id).await?;
        }
        // (not while joining: the tables are not the cluster's yet)
        let own_tables = !joining && !has_state || super::storage::has_applied(&pool).await?;
        if let Some(security) = security.as_ref().filter(|_| own_tables) {
            security.learn_cluster_id(&pool).await?;
        }
        // A node removed from the cluster (`mudd_admin cluster remove`) must
        // not come back with its old id: to return, it starts empty and
        // joins again
        if stored.is_some() && !joining {
            let known = super::storage::read_membership(&pool).await?;
            membership::refuse_if_removed(node_id, known, &seeds, security.as_ref()).await?;
        }
        info!(
            "Starting Raft node {} ({})",
            node_id,
            if cluster.is_some() {
                "cluster"
            } else {
                "single node"
            }
        );

        let (raft, world_changes, snapshots) = create_raft_node(
            node_id,
            pool.clone(),
            ClusterNetwork::new(security.clone()),
            Some(db_path.to_string()),
        )
        .await?;

        let advertise = cluster
            .as_ref()
            .map(|c| c.advertise.clone())
            .unwrap_or_default();
        // A new cluster (or single node) is initialized the first time only:
        // on a database this node has served before, the Raft state (vote,
        // log) is already persisted and initialize() is refused. A joining
        // node is brought in by the leader instead.
        // Only node 1 ever starts a cluster
        let founding = !joining && node_id == 1 && !raft.is_initialized().await?;

        let removed = Arc::new(OnceLock::new());
        let mut serving = None;
        if let Some(cluster) = cluster {
            let service =
                ClusterService::new(raft.clone(), pool.clone(), snapshots, security.clone());
            serving = Some((service.clone(), cluster.security.clone()));
            tokio::spawn(transport::serve(
                cluster.listener,
                cluster.security.clone(),
                service,
            ));
            let watch = MembershipWatch {
                raft: raft.clone(),
                node_id,
                advertise: advertise.clone(),
                security: cluster.security,
                pool: pool.clone(),
                removed: removed.clone(),
            };
            tokio::spawn(watch.run());
        }
        if founding {
            let members = BTreeMap::from([(node_id, BasicNode::new(advertise))]);
            raft.initialize(members).await?;
        }

        Ok(Self {
            raft,
            world_changes,
            node_id,
            db_path: db_path.to_string(),
            cluster: serving,
            removed,
        })
    }

    /// Coalesced wakeups for committed changes that can affect room scenes
    /// or a player's numbers.
    pub(crate) fn world_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.world_changes.clone()
    }

    /// The cluster port's service and security (None for a single node)
    pub fn cluster(&self) -> Option<&(Arc<ClusterService>, Arc<ClusterSecurity>)> {
        self.cluster.as_ref()
    }

    /// Execute a single SQL write via Raft consensus
    ///
    /// The SQL and params are replicated to all nodes before being applied.
    /// Non-deterministic values (UUIDs, timestamps) must be pre-computed.
    pub async fn execute(&self, sql: &str, params: Vec<serde_json::Value>) -> Result<Response> {
        // Inside a run (one logical change): part of its batch
        if let Some(run) = crate::db::run::current() {
            let rows = run.execute(&[(sql.to_string(), params)]).await?;
            return Ok(Response::ok(rows));
        }
        let request = Request::new(sql, params);

        debug!("Submitting write to Raft: {}", sql);

        let response = self.propose(request, None).await?;
        if !response.success {
            if let Some(ref err) = response.error {
                bail!("Raft write failed: {}", err);
            }
            bail!("Raft write failed (unknown error)");
        }

        Ok(response)
    }

    /// Have the cluster save a request: a run's, which has its turn to write,
    /// only in the term of this node it began in (`leader`); any other waits
    /// for its turn. Without a majority the answer could take forever, so the
    /// wait ends soon after this node stops leading one.
    async fn propose(&self, request: Request, leader: Option<LeaderId>) -> Result<Response> {
        let (responder, answer) = ProgressResponder::complete_only();
        let write = self.raft.write(request).responder(responder);
        let written = async {
            let _turn = match leader {
                Some(_) => None,
                None => Some(crate::db::run::write_turn().await?),
            };
            match leader {
                Some(leader) => write.with_leader(leader).await?,
                None => write.await?,
            };
            let answer = answer.await.context("Raft stopped")?;
            Ok(answer.map_err(not_primary)?.data)
        };
        let given_up = async {
            membership::lost_lead(&self.raft).await;
            tokio::time::sleep(ANSWER_LIMIT).await;
        };
        tokio::select! {
            biased;
            result = written => result,
            () = given_up => bail!(
                "this server lost touch with the cluster; the change may or may not be saved"
            ),
        }
    }

    /// Hand the lead to another node, if this one leads and there is one
    /// (before stopping: nobody then has to wait for an election)
    pub async fn hand_over(&self) {
        let term = self.raft.metrics().borrow_watched().current_term;
        if !self.is_leader() || !membership::give_up_lead(&self.raft, term).await {
            return;
        }
        let me = self.node_id;
        let wait = self.raft.wait(Some(HAND_OVER_LIMIT));
        let taken = wait
            .metrics(
                |m| m.current_leader.is_some_and(|leader| leader != me),
                "another leader",
            )
            .await;
        match taken {
            Ok(m) => info!("cluster: handed over to node {:?}", m.current_leader),
            Err(e) => info!("cluster: stopping without a successor: {}", e),
        }
    }

    /// See to it that the cluster has an id (its data may be older than
    /// such ids)
    pub(crate) async fn identify_cluster(&self, pool: &SqlitePool) -> Result<()> {
        if super::identity::read(pool).await?.is_some() {
            return Ok(());
        }
        let (sql, params) = super::identity::first_id();
        self.execute(&sql, params).await?;
        Ok(())
    }

    /// Like [`Self::execute`], but inside a run the write stands even if the
    /// run fails (see db::run)
    pub async fn execute_kept(
        &self,
        sql: &str,
        params: Vec<serde_json::Value>,
    ) -> Result<Response> {
        if let Some(run) = crate::db::run::current() {
            let rows = run.execute_kept(&[(sql.to_string(), params)]).await?;
            return Ok(Response::ok(rows));
        }
        self.execute(sql, params).await
    }

    /// Execute a batch of SQL statements atomically via Raft consensus
    ///
    /// The statements are one log entry, applied in one transaction: if any
    /// fails, none are applied and an error is returned.
    pub async fn execute_batch(
        &self,
        statements: Vec<(String, Vec<serde_json::Value>)>,
    ) -> Result<()> {
        // Inside a run (one logical change): part of its batch
        if let Some(run) = crate::db::run::current() {
            run.execute(&statements).await?;
            return Ok(());
        }
        self.execute_batch_direct(statements).await
    }

    /// Propose a batch now, even inside a run (for writes that must not
    /// wait for, or depend on, the run: e.g. billing an external call)
    pub async fn execute_batch_direct(
        &self,
        statements: Vec<(String, Vec<serde_json::Value>)>,
    ) -> Result<()> {
        self.propose_batch(statements, None).await
    }

    async fn propose_batch(
        &self,
        statements: Vec<(String, Vec<serde_json::Value>)>,
        leader: Option<LeaderId>,
    ) -> Result<()> {
        let response = self.propose(Request::batch(statements), leader).await?;
        if !response.success {
            bail!(
                "Batch failed: {}",
                response.error.as_deref().unwrap_or("unknown error")
            );
        }
        Ok(())
    }

    /// Wait for this node to have a leader (either self or another node)
    pub async fn wait_for_leader(&self, timeout: Duration) -> Result<()> {
        let start = std::time::Instant::now();

        loop {
            if start.elapsed() > timeout {
                bail!("Timeout waiting for Raft leader");
            }

            let metrics = self.raft.metrics().borrow_watched().clone();

            if let Err(fatal) = metrics.running_state {
                bail!(self.removed.get().cloned().unwrap_or(fatal.to_string()));
            }

            if let Some(leader) = metrics.current_leader {
                info!("Raft leader elected: node {}", leader);
                return Ok(());
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Resolves when the Raft core stops: a fatal error (e.g. the state
    /// machine could not apply a committed entry) or a shutdown. Returns
    /// the reason. After this every write fails, so the server must stop.
    pub async fn stopped(&self) -> String {
        let mut metrics = self.raft.metrics();
        loop {
            if let Err(fatal) = &metrics.borrow_watched().running_state {
                let fatal = fatal.to_string();
                return self.removed.get().cloned().unwrap_or(fatal);
            }
            if metrics.changed().await.is_err() {
                return "Raft core exited".to_string();
            }
        }
    }

    /// Get the Raft instance (for advanced operations)
    pub fn raft(&self) -> &GameRaft {
        &self.raft
    }

    /// Get this node's ID
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// Get the database path
    pub fn db_path(&self) -> &str {
        &self.db_path
    }

    /// Whether this node leads, and has lately heard from a majority
    pub fn is_leader(&self) -> bool {
        membership::lease_left(&self.raft.metrics().borrow_watched()).is_some()
    }

    /// Get the current leader's node ID (if known)
    pub fn current_leader(&self) -> Option<NodeId> {
        self.raft.metrics().borrow_watched().current_leader
    }
}

/// Before founding a cluster: who takes this node for a member of its
/// cluster (this machine has lost its disk)
async fn called_by_cluster(setup: &ClusterSetup, pool: &SqlitePool) -> Result<Option<Caller>> {
    let own = super::identity::read(pool).await?;
    let ClusterSetup {
        listener,
        security,
        founding_wait,
        ..
    } = setup;
    Ok(transport::called_by_cluster(listener, security, own.as_deref(), *founding_wait).await)
}

/// `--join` is for a database without data: what it holds would be lost, or
/// the server would go on by itself as if it had joined
pub(super) async fn refuse_to_leave_data(pool: &SqlitePool, joining: bool) -> Result<()> {
    const INSTEAD: &str = "to join a cluster give --database a new file, which mudd creates; to \
                           go on with this one leave out --join";
    let holds = async |sql: &'static str| sqlx::query_scalar::<_, bool>(sql).fetch_one(pool).await;
    if joining {
        // (mudd_init makes one account)
        let data = "SELECT EXISTS (SELECT 1 FROM universes)
                        OR (SELECT COUNT(*) FROM accounts) > 1";
        if holds(data).await? {
            bail!("--join: this database holds data, which joining would replace: {INSTEAD}");
        }
        return Ok(());
    }
    let members = super::storage::read_membership(pool).await?;
    let alone = members.is_none_or(|m| m.nodes().count() <= 1);
    // (one left of several may still have --join on its command line)
    if alone && !holds("SELECT EXISTS (SELECT 1 FROM cluster_nodes)").await? {
        bail!("--join: this database is a server of its own: {INSTEAD}");
    }
    Ok(())
}

/// Commits runs in one term of this node as the primary. A run reads, then
/// writes: if another node led in between, what it read may be out of date,
/// so it must not be saved, even if this node leads again by then.
pub struct TermWriter {
    pub writer: Arc<RaftWriter>,
    /// The term the run began in (None: this node was not the primary)
    pub leader: Option<LeaderId>,
}

impl crate::db::run::Committer for TermWriter {
    fn commit<'a>(
        &'a self,
        statements: Vec<crate::db::run::Statement>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let Some(leader) = self.leader else {
                bail!("not the primary");
            };
            self.writer.propose_batch(statements, Some(leader)).await
        })
    }
}

/// A write refused because this node is not the leader says so plainly
/// (only the primary writes; see docs/cluster-design.md)
fn not_primary(e: ClientWriteError<super::TypeConfig>) -> anyhow::Error {
    match e {
        ClientWriteError::ForwardToLeader(f) => anyhow::anyhow!(
            "not the primary (the primary is node {})",
            f.leader_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ),
        ClientWriteError::LogEntryDiscarded(_) => {
            anyhow::anyhow!("the primary changed; the change may or may not be saved")
        }
        _ => anyhow::Error::new(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private database path for the Raft config (never a shared fixed
    /// path: parallel tests would collide)
    fn test_db_path() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db").to_string_lossy().to_string();
        (dir, path)
    }
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_pool_with_raft_tables() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        // Create raft tables
        sqlx::query(
            "CREATE TABLE raft_log (
                log_index INTEGER PRIMARY KEY,
                term INTEGER NOT NULL,
                leader_node INTEGER NOT NULL DEFAULT 0,
                entry_type TEXT NOT NULL,
                payload TEXT,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "CREATE TABLE raft_vote (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                term INTEGER NOT NULL,
                node_id INTEGER,
                committed INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "CREATE TABLE raft_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Create a test table for write operations
        sqlx::query("CREATE TABLE test_data (id TEXT PRIMARY KEY, value TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        pool
    }

    #[tokio::test]
    async fn test_single_node_writer_creation() {
        let pool = test_pool_with_raft_tables().await;
        let (_dir, db_path) = test_db_path();
        let writer = RaftWriter::single_node(pool, &db_path).await;
        assert!(writer.is_ok());
    }

    #[tokio::test]
    async fn test_single_node_write() {
        let pool = test_pool_with_raft_tables().await;
        let (_dir, db_path) = test_db_path();
        let writer = RaftWriter::single_node(pool, &db_path).await.unwrap();

        // Wait for leader election
        writer
            .wait_for_leader(Duration::from_secs(5))
            .await
            .unwrap();

        // Execute a write
        let response = writer
            .execute(
                "INSERT INTO test_data (id, value) VALUES (?, ?)",
                vec![
                    serde_json::json!("test-id"),
                    serde_json::json!("test-value"),
                ],
            )
            .await
            .unwrap();

        assert!(response.success);
        assert_eq!(response.rows_affected, 1);
    }

    #[tokio::test]
    async fn test_is_leader() {
        let pool = test_pool_with_raft_tables().await;
        let (_dir, db_path) = test_db_path();
        let writer = RaftWriter::single_node(pool, &db_path).await.unwrap();

        writer
            .wait_for_leader(Duration::from_secs(5))
            .await
            .unwrap();

        // Single-node should always be leader
        assert!(writer.is_leader());
        assert_eq!(writer.current_leader(), Some(1));
    }

    /// Concurrent writes (which openraft batches into shared appends and
    /// applies) all commit, each with its own response
    #[tokio::test]
    async fn test_concurrent_writes() {
        let pool = test_pool_with_raft_tables().await;
        let (_dir, db_path) = test_db_path();
        let writer = std::sync::Arc::new(
            RaftWriter::single_node(pool.clone(), &db_path)
                .await
                .unwrap(),
        );
        writer
            .wait_for_leader(Duration::from_secs(5))
            .await
            .unwrap();

        let tasks: Vec<_> = (0..50)
            .map(|i| {
                let writer = writer.clone();
                tokio::spawn(async move {
                    writer
                        .execute(
                            "INSERT INTO test_data (id, value) VALUES (?, ?)",
                            vec![serde_json::json!(format!("id-{}", i)), serde_json::json!(i)],
                        )
                        .await
                })
            })
            .collect();
        for task in tasks {
            let response = task.await.unwrap().unwrap();
            assert_eq!(response.rows_affected, 1);
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM test_data")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 50);
    }

    /// stopped() resolves once the Raft core is gone
    #[tokio::test]
    async fn test_stopped_resolves_when_core_stops() {
        let pool = test_pool_with_raft_tables().await;
        let (_dir, db_path) = test_db_path();
        let writer = RaftWriter::single_node(pool, &db_path).await.unwrap();
        writer
            .wait_for_leader(Duration::from_secs(5))
            .await
            .unwrap();
        writer.raft().shutdown().await.unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(5), writer.stopped())
            .await
            .expect("stopped() should resolve after shutdown");
        assert!(!reason.is_empty());
    }

    /// A run is saved in the term it began in, and in no other
    #[tokio::test]
    async fn test_run_of_another_term_is_not_saved() {
        use crate::db::run::Committer;

        let pool = crate::db::test_utils::test_pool().await;
        let writer = RaftWriter::single_node(pool.clone(), ":memory:").await;
        let writer = Arc::new(writer.unwrap());
        writer
            .wait_for_leader(Duration::from_secs(10))
            .await
            .unwrap();
        let vote = writer
            .raft()
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex);
        let now = *vote.await.unwrap().committed_leader_id();
        let mut ended = now;
        ended.term -= 1;

        let save = async |leader: Option<LeaderId>, key: &str| {
            let run = TermWriter {
                writer: writer.clone(),
                leader,
            };
            let sql = "INSERT INTO server_settings (key, value) VALUES (?, 'x')";
            let insert = (sql.to_string(), vec![serde_json::json!(key)]);
            run.commit(vec![insert]).await
        };
        assert!(save(None, "never").await.is_err());
        assert!(save(Some(ended), "ended").await.is_err());
        save(Some(now), "now").await.unwrap();
        let saved: Vec<String> =
            sqlx::query_scalar("SELECT key FROM server_settings WHERE value = 'x'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(saved, ["now"]);
    }
}
