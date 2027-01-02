//! Administration with the `mudd_admin` tool: global access levels, password
//! resets, and the cluster that a server is in
//!
//! Global admins and owners exist only through this tool (and `mudd_init`
//! for the first admin): there is no Lua or HTTP path to a global level.
//! On a single node it writes the database directly, so run it while mudd
//! is stopped; in a cluster the change goes through the leader (Raft).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use crate::auth::accounts::{AccountService, check_new_password};
use crate::db::Database;
use crate::db::files::DatabaseLock;
use crate::raft::ClusterSecurity;
use crate::raft::invitation::Invitation;
use crate::raft::setup;
use crate::raft::transport::{ClusterStatus, MemberStatus, PeerClient};

/// A global level `mudd_admin set-level` can set
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalLevel {
    Admin,
    Owner,
    /// No global level (stored as `player`; per-universe levels still apply)
    None,
}

impl std::str::FromStr for GlobalLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "admin" => Ok(Self::Admin),
            "owner" => Ok(Self::Owner),
            "none" => Ok(Self::None),
            other => Err(format!(
                "unknown level {:?}: use admin, owner or none",
                other
            )),
        }
    }
}

impl GlobalLevel {
    fn stored(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Owner => "owner",
            Self::None => "player",
        }
    }
}

/// Open a single node's database for a change made while mudd is stopped.
/// Refuses a cluster member's database: changing one copy would leave the
/// others different. `instead` says what to do there.
async fn open_single_node(db_path: &Path, instead: &str) -> Result<(Database, DatabaseLock)> {
    let lock = DatabaseLock::take(db_path)?;
    let db = Database::open(&db_path.to_string_lossy()).await?;
    if crate::init::in_cluster(db.pool()).await? {
        bail!("this database belongs to a cluster: {}", instead);
    }
    Ok((db, lock))
}

/// Make the cluster node whose database is at `db_path` (stopped) the only
/// member of a new cluster, with the data it has: its id
///
/// # Errors
/// The database is in use, or not a cluster member's.
pub async fn recover(db_path: &Path) -> Result<u64> {
    let _lock = DatabaseLock::take(db_path)?;
    let db = Database::open(&db_path.to_string_lossy()).await?;
    let node_id = crate::raft::storage::make_sole_member(db.pool()).await?;
    db.pool().close().await;
    Ok(node_id)
}

/// An invitation to the cluster of the server whose database is at `db_path`,
/// which may be running
///
/// # Errors
/// The server is in no cluster, or in one with the operator's certificates.
pub async fn invite(db_path: &Path) -> Result<Invitation> {
    let pool = read_only(db_path).await?;
    setup::invitation(&pool).await
}

/// How to reach the running server whose database is at `db_path`, for a tool
///
/// # Errors
/// As [`invite`].
pub async fn own_access(db_path: &Path) -> Result<(String, ClusterSecurity)> {
    let pool = read_only(db_path).await?;
    setup::own_access(&pool).await
}

async fn read_only(db_path: &Path) -> Result<sqlx::SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true);
    let pool = SqlitePoolOptions::new().max_connections(1);
    let pool = pool.connect_with(options).await;
    pool.with_context(|| format!("cannot read {}", db_path.display()))
}

/// The servers of the cluster of the running server whose database is at
/// `db_path`, in words
///
/// # Errors
/// As [`invite`], or the server does not answer.
pub async fn servers(db_path: &Path) -> Result<String> {
    let (addr, security) = own_access(db_path).await?;
    let security = Arc::new(security);
    let status = async |addr: &str| {
        let client = PeerClient::new(addr.to_string(), security.clone());
        client.status().await
    };
    let here = status(&addr).await;
    let here = here.map_err(|e| anyhow::anyhow!("this server does not answer ({addr}): {e}"))?;
    // (the leader knows best how the others are)
    let leader = here.members.iter().find(|m| Some(m.node_id) == here.leader);
    let (seen, leads) = match leader {
        Some(leader) if leader.node_id == here.node_id => (here, true),
        Some(leader) => match status(&leader.addr).await {
            Ok(seen) => (seen, true),
            Err(_) => (here, false),
        },
        None => (here, false),
    };
    Ok(describe(&seen, leads))
}

/// Longest silence of a server that is well: the leader calls several times
/// a second
const QUIET: u64 = 5_000;

/// Log entries that a server which is well may be behind in a busy moment
const FAR_BEHIND: u64 = 100;

/// `leads`: whether the leader that `status` names was found to answer
fn describe(status: &ClusterStatus, leads: bool) -> String {
    let leader = status.leader.filter(|_| leads);
    let mut text = String::new();
    for member in &status.members {
        let state = if leader == Some(member.node_id) {
            "runs the game".to_string()
        } else if leader.is_some() {
            state_of(member, status.last_log_index)
        } else if member.node_id == status.node_id {
            "answers".to_string()
        } else if status.leader == Some(member.node_id) {
            "does not answer".to_string()
        } else {
            "not known".to_string()
        };
        text += &format!("server {}  {}  {}\n", member.node_id, member.addr, state);
    }
    if leader.is_none() {
        text += "\nNo server runs the game now. Start the servers that are down. If they are lost \
                 for good,\nstop mudd on one that is left and run there:\n  mudd_admin \
                 --database <DATABASE> recover\n";
    }
    text
}

/// How a server is that does not lead, as the leader sees it
fn state_of(member: &MemberStatus, last: Option<u64>) -> String {
    let missing = last
        .unwrap_or(0)
        .saturating_sub(member.log_index.unwrap_or(0));
    let silence = match member.last_contact_ms {
        Some(ms) if ms <= QUIET && missing > FAR_BEHIND => return "getting its data".to_string(),
        Some(ms) if ms <= QUIET && member.voter => return "ready to take over".to_string(),
        Some(ms) if ms <= QUIET => return "ready, standing by".to_string(),
        Some(ms) => format!(" for {} s", ms / 1000),
        None => String::new(),
    };
    let why = member.problem.as_ref();
    let why = why.map_or(String::new(), |why| format!(" ({why})"));
    format!("does not answer{silence}{why}")
}

/// Set `username`'s password in the database at `db_path` (offline, single
/// node), for an admin who is locked out. Ends the account's login.
///
/// # Errors
/// An unacceptable password, an unknown account, or a cluster's database.
pub async fn reset_password(db_path: &Path, username: &str, password: &str) -> Result<()> {
    check_new_password(password).map_err(anyhow::Error::msg)?;
    let (db, _lock) = open_single_node(
        db_path,
        "make another account an owner with `mudd_admin cluster ... set-level` \
         and reset the password as that owner, with \
         POST /admin/accounts/{id}/password",
    )
    .await?;
    let service = AccountService::offline(db.pool().clone());
    let Some(account) = service.get_by_username(username).await? else {
        bail!("no account named {:?}", username);
    };
    service.reset_password(&account.id, password).await?;
    db.pool().close().await;
    Ok(())
}

/// Set `username`'s global level in the database at `db_path` (offline,
/// single node; in a cluster use `mudd_admin cluster set-level`)
pub async fn set_global_level(db_path: &Path, username: &str, level: GlobalLevel) -> Result<()> {
    let (db, _lock) = open_single_node(
        db_path,
        "set levels through it with `mudd_admin cluster ... set-level` instead",
    )
    .await?;
    let service = AccountService::offline(db.pool().clone());
    apply_global_level(&service, db.pool(), username, level).await?;
    db.pool().close().await;
    Ok(())
}

/// Set `username`'s global level through `service` (offline, or through
/// Raft on a cluster's primary). Refuses to remove the last global admin or
/// owner (mudd will not start without one).
pub async fn apply_global_level(
    service: &AccountService,
    pool: &sqlx::SqlitePool,
    username: &str,
    level: GlobalLevel,
) -> Result<()> {
    let Some(account) = service.get_by_username(username).await? else {
        bail!("no account named {:?}", username);
    };

    let is_admin = matches!(account.access_level.as_str(), "admin" | "owner");
    if is_admin && level == GlobalLevel::None {
        let admins: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM accounts WHERE access_level IN ('admin', 'owner')",
        )
        .fetch_one(pool)
        .await?;
        if admins <= 1 {
            bail!(
                "{:?} is the last global admin or owner; promote another account first",
                username
            );
        }
    }

    service
        .set_access_level(&account.id, level.stored())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    async fn fresh_db(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("admin.db");
        crate::init::init_database(
            &path,
            Some("root"),
            Some("rootpass123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();
        let db = Database::open(&path.to_string_lossy()).await.unwrap();
        AccountService::offline(db.pool().clone())
            .create("alice", "alicepass1")
            .await
            .unwrap();
        db.pool().close().await;
        path
    }

    async fn level_of(path: &Path, username: &str) -> String {
        let db = Database::open(&path.to_string_lossy()).await.unwrap();
        let account = AccountService::offline(db.pool().clone())
            .get_by_username(username)
            .await
            .unwrap()
            .unwrap();
        db.pool().close().await;
        account.access_level
    }

    #[tokio::test]
    async fn test_set_global_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = fresh_db(&dir).await;

        set_global_level(&path, "alice", GlobalLevel::Owner)
            .await
            .unwrap();
        assert_eq!(level_of(&path, "alice").await, "owner");
        set_global_level(&path, "alice", GlobalLevel::Admin)
            .await
            .unwrap();
        assert_eq!(level_of(&path, "alice").await, "admin");
        set_global_level(&path, "alice", GlobalLevel::None)
            .await
            .unwrap();
        assert_eq!(level_of(&path, "alice").await, "player");

        assert!(
            set_global_level(&path, "nobody", GlobalLevel::Admin)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_reset_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = fresh_db(&dir).await;
        reset_password(&path, "root", "new-rootpass").await.unwrap();
        let db = Database::open(&path.to_string_lossy()).await.unwrap();
        let service = AccountService::offline(db.pool().clone());
        assert!(service.login("root", "rootpass123").await.is_err());
        assert!(service.login("root", "new-rootpass").await.is_ok());
        db.pool().close().await;

        assert!(reset_password(&path, "root", "short").await.is_err());
        assert!(
            reset_password(&path, "nobody", "long-enough")
                .await
                .is_err()
        );
    }

    /// The last global admin cannot be removed
    #[tokio::test]
    async fn test_last_admin_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = fresh_db(&dir).await;
        let err = set_global_level(&path, "root", GlobalLevel::None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("last global admin"), "{}", err);
        assert_eq!(level_of(&path, "root").await, "admin");

        // With a second admin, the first can step down
        set_global_level(&path, "alice", GlobalLevel::Admin)
            .await
            .unwrap();
        set_global_level(&path, "root", GlobalLevel::None)
            .await
            .unwrap();
        assert_eq!(level_of(&path, "root").await, "player");
    }

    #[test]
    fn test_parse_level() {
        assert_eq!("admin".parse::<GlobalLevel>(), Ok(GlobalLevel::Admin));
        assert_eq!("none".parse::<GlobalLevel>(), Ok(GlobalLevel::None));
        assert!("wizard".parse::<GlobalLevel>().is_err());
    }

    /// A database whose recorded membership has several nodes belongs to a
    /// cluster even if cluster_nodes is empty (a cluster upgraded from an
    /// older schema): the offline tool refuses it
    #[tokio::test]
    async fn test_refuses_cluster_database_by_membership() {
        let dir = tempfile::tempdir().unwrap();
        let path = fresh_db(&dir).await;
        let db = Database::open(&path.to_string_lossy()).await.unwrap();
        sqlx::query("INSERT OR REPLACE INTO raft_meta (key, value) VALUES ('last_membership', ?)")
            .bind(r#"{"log_id":null,"membership":{"configs":[[1,2]],"nodes":{"1":{"addr":"a:1"},"2":{"addr":"b:2"}}}}"#)
            .execute(db.pool())
            .await
            .unwrap();
        db.pool().close().await;
        let err = set_global_level(&path, "alice", GlobalLevel::Admin)
            .await
            .expect_err("a cluster member's database");
        assert!(err.to_string().contains("cluster"), "{}", err);
    }
}
