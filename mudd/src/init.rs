//! Database initialization module
//!
//! Provides one-time database setup functionality for the mudd_init tool.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::json;
use sqlx::{ConnectOptions, Connection};
use tracing::info;

use crate::auth::accounts::AccountService;
use crate::db::Database;
use crate::db::files::{self, DatabaseLock};
use crate::db::run::Statement;

/// Create an empty database for a node that will join a cluster: the
/// schema only. Refuses an existing file (a joining node must start empty;
/// its data arrives in a snapshot from the cluster).
pub async fn init_empty_database(path: &Path) -> Result<()> {
    let _lock = DatabaseLock::take(path)?;
    if path.exists() {
        bail!(
            "{} already exists; a node joining a cluster starts from an empty database",
            path.display()
        );
    }
    create_empty(path).await
}

/// [`init_empty_database`] for who has the lock, and has checked
pub(crate) async fn create_empty(path: &Path) -> Result<()> {
    create(path, async |_| Ok(())).await?;
    info!("Created empty database at {}", path.display());
    Ok(())
}

/// Initialize or upgrade a game server database (idempotent)
///
/// # Arguments
/// * `path` - Path to the SQLite database file (creates new or upgrades existing)
/// * `admin_username` - Username for the admin account (required for new DB only)
/// * `admin_password` - Password for the admin account (required for new DB only)
/// * `libs` - Map of library name to Lua source code (additional libs)
/// * `core_lib_dir` - Optional path to core mudlib directory (defaults to "lib/")
///
/// # Behavior
/// * If database doesn't exist: creates new DB, requires admin credentials
/// * If database exists: runs migrations, refreshes mudlib, ignores credentials
///
/// # Errors
/// * New database without admin credentials
/// * Password too short (for new database)
/// * Database creation/migration fails (then there is no new database)
/// * Another process uses the database
pub async fn init_database(
    path: &Path,
    admin_username: Option<&str>,
    admin_password: Option<&str>,
    libs: HashMap<String, String>,
    core_lib_dir: Option<&Path>,
) -> Result<()> {
    let _lock = DatabaseLock::take(path)?;
    if !path.exists() {
        let admin = Admin::new(admin_username, admin_password)?;
        return create_with_data(path, admin, &libs, core_lib_dir).await;
    }

    info!("Upgrading existing database at {}", path.display());
    let db = Database::open_for_migration(utf8(path)?).await?;
    // A cluster's tables change through the cluster only, or its copies
    // would differ
    if in_cluster(db.pool()).await? {
        info!(
            "Database upgrade complete. This node is in a cluster: the mudlib was not touched; \
             load it with `mudd_admin cluster load-mudlib` once the cluster runs"
        );
    } else {
        store_libraries(&db, &libs, core_lib_dir).await?;
        info!("Database upgrade complete");
    }
    db.pool().close().await;
    Ok(())
}

/// Replace a database, if there is one, by a new one (`mudd_init --force`).
/// The old one is there until the new one is complete.
///
/// # Errors
/// As [`init_database`] for a new database; the old one is then untouched.
pub async fn replace_database(
    path: &Path,
    admin_username: Option<&str>,
    admin_password: Option<&str>,
    libs: HashMap<String, String>,
    core_lib_dir: Option<&Path>,
) -> Result<()> {
    let _lock = DatabaseLock::take(path)?;
    let admin = Admin::new(admin_username, admin_password)?;
    create_with_data(path, admin, &libs, core_lib_dir).await
}

/// Who gets the first account of a new database
struct Admin<'a> {
    username: &'a str,
    password: &'a str,
}

impl<'a> Admin<'a> {
    fn new(username: Option<&'a str>, password: Option<&'a str>) -> Result<Self> {
        let missing = |what: &str| {
            anyhow::anyhow!(
                "{what} required for a new database (MUDD_ADMIN_USERNAME and MUDD_ADMIN_PASSWORD)"
            )
        };
        let username = username.ok_or_else(|| missing("Admin username"))?;
        let password = password.ok_or_else(|| missing("Admin password"))?;
        if password.len() < 8 {
            bail!("Admin password must be at least 8 characters");
        }
        Ok(Self { username, password })
    }
}

async fn create_with_data(
    path: &Path,
    admin: Admin<'_>,
    libs: &HashMap<String, String>,
    core_lib_dir: Option<&Path>,
) -> Result<()> {
    info!("Creating new database at {}", path.display());
    create(path, async |db| {
        let service = AccountService::offline(db.pool().clone());
        let account = service.create(admin.username, admin.password).await?;
        service.set_access_level(&account.id, "admin").await?;
        info!("Created admin account '{}'", admin.username);
        let (sql, params) = crate::raft::identity::first_id();
        let query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
        crate::raft::storage::bind_params(query, &sql, &params)
            .execute(db.pool())
            .await?;
        store_libraries(db, libs, core_lib_dir).await
    })
    .await?;
    info!("Database initialization complete");
    Ok(())
}

/// Make a new database, with what `fill` puts in it. It takes its place only
/// when complete: nothing later could tell a half-made one, or repair it.
async fn create(path: &Path, fill: impl AsyncFnOnce(&Database) -> Result<()>) -> Result<()> {
    let path = &files::resolve(path)?;
    let unfinished = files::unfinished(path);
    files::remove(&unfinished)?;
    files::create_private(&unfinished)?;
    let made = async {
        let db = Database::new(Some(utf8(&unfinished)?)).await?;
        let filled = fill(&db).await;
        db.pool().close().await;
        filled?;
        empty_journal(&unfinished).await
    };
    if let Err(e) = made.await {
        files::remove(&unfinished)?;
        return Err(e);
    }
    Ok(files::put_in_place(&unfinished, path)?)
}

/// Move what is in a database's journal into its file, which then is all of
/// it. Closing does that only mostly: when several connections close at once,
/// each can take another for the last one, whose task it is.
async fn empty_journal(path: &Path) -> Result<()> {
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path);
    let mut conn = options.connect().await?;
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    if busy != 0 {
        bail!("something else uses {}", path.display());
    }
    Ok(())
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("database path is not UTF-8"))
}

/// Load the core mudlib (always refreshed), and store any further libraries
async fn store_libraries(
    db: &Database,
    libs: &HashMap<String, String>,
    core_lib_dir: Option<&Path>,
) -> Result<()> {
    let lib_dir = core_lib_dir.unwrap_or(Path::new("lib"));
    if lib_dir.is_dir() {
        info!("Loading core mudlib from {}...", lib_dir.display());
        let files = read_mudlib(lib_dir)?;
        let mut tx = db.pool().begin().await?;
        for (sql, params) in mudlib_statements(&files) {
            let query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            crate::raft::storage::bind_params(query, &sql, &params)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        info!("Loaded {} core mudlib files", files.len());
    } else {
        info!(
            "No core mudlib directory found at {} (skipping)",
            lib_dir.display()
        );
    }

    for (name, source) in libs {
        let (hash, (sql, params)) = code_statement(source, &crate::clock::rfc3339_now());
        let query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
        crate::raft::storage::bind_params(query, &sql, &params)
            .execute(db.pool())
            .await?;
        info!("Stored library {} -> {}", name, &hash[..12]);
    }
    Ok(())
}

/// Whether this database belongs to a node of a cluster
pub(crate) async fn in_cluster(pool: &sqlx::SqlitePool) -> Result<bool> {
    let membership = crate::raft::storage::read_membership(pool).await?;
    Ok(membership.is_some_and(|m| m.nodes().count() > 1))
}

/// The libraries in a mudlib directory: each `.lua` file's name and source
pub fn read_mudlib(dir: &Path) -> Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "lua") {
            continue;
        }
        let name = path.file_stem().and_then(|s| s.to_str());
        let name = name.ok_or_else(|| anyhow::anyhow!("Invalid lib filename"))?;
        files.push((name.to_string(), std::fs::read_to_string(&path)?));
    }
    files.sort();
    Ok(files)
}

/// The writes that make these libraries the core mudlib new worlds get
pub fn mudlib_statements(files: &[(String, String)]) -> Vec<Statement> {
    let now = crate::clock::rfc3339_now();
    let of_one = |(name, source): &(String, String)| {
        let (hash, code) = code_statement(source, &now);
        let core_lib = (
            "INSERT OR REPLACE INTO core_lib_hashes (name, hash, updated_at) VALUES (?, ?, ?)"
                .to_string(),
            vec![json!(name), json!(hash), json!(now)],
        );
        [code, core_lib]
    };
    files.iter().flat_map(of_one).collect()
}

/// Store code (content-addressed): its hash, and the write
fn code_statement(source: &str, now: &str) -> (String, Statement) {
    use sha2::{Digest, Sha256};

    let hash = hex::encode(Sha256::digest(source.as_bytes()));
    let insert = (
        "INSERT OR IGNORE INTO code_store (hash, source, created_at) VALUES (?, ?, ?)".to_string(),
        vec![json!(hash), json!(source), json!(now)],
    );
    (hash, insert)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_init_database_creates_new() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();

        // Verify file was created
        assert!(db_path.exists());

        // Verify admin account exists with correct level
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        let service = AccountService::offline(db.pool().clone());
        let account = service.get_by_username("admin").await.unwrap().unwrap();
        assert_eq!(account.access_level, "admin");
    }

    #[tokio::test]
    async fn test_init_database_upgrade_existing() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create first
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();

        // Run again - should succeed (idempotent upgrade)
        let result = init_database(&db_path, None, None, HashMap::new(), None).await;
        assert!(result.is_ok());

        // Verify admin account still exists
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        let service = AccountService::offline(db.pool().clone());
        let account = service.get_by_username("admin").await.unwrap().unwrap();
        assert_eq!(account.access_level, "admin");
    }

    /// A database older than the current schema is refused by mudd and
    /// (with no upgrade steps from its version) by mudd_init, with a clear
    /// error instead of failing at runtime
    #[tokio::test]
    async fn test_old_schema_version_is_refused() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();

        // Pretend it predates schema versioning
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            sqlx::query("PRAGMA user_version = 0")
                .execute(db.pool())
                .await
                .unwrap();
            db.pool().close().await;
        }

        let err = Database::open(db_path.to_str().unwrap())
            .await
            .err()
            .expect("mudd must refuse an old schema");
        assert!(err.to_string().contains("schema version"), "{}", err);

        let err = init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .expect_err("mudd_init has no upgrade from version 0");
        assert!(err.to_string().contains("schema version 0"), "{}", err);
    }

    #[tokio::test]
    async fn test_init_database_new_requires_credentials() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Try without credentials - should fail
        let result = init_database(&db_path, None, None, HashMap::new(), None).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("username required")
        );
    }

    #[tokio::test]
    async fn test_init_database_password_validation() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let result =
            init_database(&db_path, Some("admin"), Some("short"), HashMap::new(), None).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("8 characters"));
    }

    #[tokio::test]
    async fn test_init_database_with_libs() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        // Use a non-existent path for core_lib_dir so no core libs are loaded
        let empty_lib_dir = temp_dir.path().join("no_libs");

        let mut libs = HashMap::new();
        libs.insert("test".to_string(), "-- Test lib\nreturn {}".to_string());

        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            libs,
            Some(empty_lib_dir.as_path()),
        )
        .await
        .unwrap();

        // Verify lib was stored (only the additional lib, no core libs)
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM code_store")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count.0, 1);
    }

    /// Upgrades chain: a version 6 database gets the credits holder trigger
    /// (7), the actions table (8), cluster_nodes (9), online_players (10)
    /// payment_requests (11), applied_commands (12), combat and deadlines
    /// (13)
    #[tokio::test]
    async fn test_upgrade_6_to_13() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            sqlx::query("DROP TRIGGER credits_holder_exists")
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query("DROP TABLE actions")
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query("DROP TABLE cluster_nodes")
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query("DROP TABLE online_players")
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query("DROP TABLE payment_requests")
                .execute(db.pool())
                .await
                .unwrap();
            for sql in [
                "DROP TABLE applied_commands",
                "DROP TABLE combat",
                "DROP TABLE deadlines",
            ] {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
            sqlx::query("PRAGMA user_version = 6")
                .execute(db.pool())
                .await
                .unwrap();
            db.pool().close().await;
        }
        init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .expect("mudd_init upgrades 6 -> 13");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            db.schema_version().await.unwrap(),
            crate::db::SCHEMA_VERSION
        );
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
             AND name IN ('actions', 'cluster_nodes', 'online_players', 'payment_requests',
                          'applied_commands', 'combat', 'deadlines')",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(tables, 7);
        let triggers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'credits_holder_exists'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(triggers, 1);
    }

    /// 15 -> 16 adds the server settings and bans, keeping what is there
    #[tokio::test]
    async fn test_upgrade_15_to_16() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v15.db");
        let credentials = (Some("admin"), Some("password123"));
        init_database(&db_path, credentials.0, credentials.1, HashMap::new(), None)
            .await
            .unwrap();
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            sqlx::raw_sql("DROP TABLE bans; DROP TABLE server_settings; PRAGMA user_version = 15;")
                .execute(db.pool())
                .await
                .unwrap();
            db.pool().close().await;
        }
        assert!(Database::open(db_path.to_str().unwrap()).await.is_err());
        init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .expect("mudd_init upgrades 15 -> 16");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(accounts, 1);

        // One ban per account and scope, the whole server included
        let ban = "INSERT INTO bans SELECT id, NULL, '', id, '' FROM accounts";
        sqlx::query(ban).execute(db.pool()).await.unwrap();
        assert!(sqlx::query(ban).execute(db.pool()).await.is_err());
    }

    /// 14 -> 15 anchors heartbeats (started_at), keeping existing ones, and
    /// adds timers.attempts
    #[tokio::test]
    async fn test_upgrade_14_to_15() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v14.db");
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            // One batch on one connection (a version-14 heartbeats table)
            sqlx::raw_sql(
                "DROP TABLE heartbeats;
                 CREATE TABLE heartbeats (universe_id TEXT NOT NULL, object_id TEXT NOT NULL,
                   interval_ms INTEGER NOT NULL, PRIMARY KEY (universe_id, object_id));
                 INSERT INTO heartbeats VALUES ('u', '/clock', 2000);
                 ALTER TABLE timers RENAME TO timers_v15;
                 CREATE TABLE timers (id TEXT PRIMARY KEY, universe_id TEXT NOT NULL,
                   object_id TEXT NOT NULL, method TEXT NOT NULL, fire_at INTEGER NOT NULL,
                   args TEXT, created_at TEXT NOT NULL DEFAULT (datetime('now')));
                 DROP TABLE timers_v15;
                 PRAGMA user_version = 14;",
            )
            .execute(db.pool())
            .await
            .unwrap();
            db.pool().close().await;
        }
        init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .expect("mudd_init upgrades 14 -> 15");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            db.schema_version().await.unwrap(),
            crate::db::SCHEMA_VERSION
        );
        let (interval, started): (i64, i64) =
            sqlx::query_as("SELECT interval_ms, started_at FROM heartbeats")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!((interval, started), (2000, 0));
        let attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('timers') WHERE name = 'attempts'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(attempts, 1, "timers count their tries to fire");
    }

    /// 13 -> 14 rebuilds deadlines with every kind (an early version-13
    /// table lacked some) and creates every trigger
    #[tokio::test]
    async fn test_upgrade_13_to_14() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v13.db");
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            for sql in [
                "DROP TRIGGER reset_on_insert",
                "DROP TRIGGER reset_on_update",
                "DROP TABLE deadlines",
                "CREATE TABLE deadlines (universe_id TEXT NOT NULL, object_id TEXT NOT NULL,
                   kind TEXT NOT NULL CHECK (kind IN ('decay', 'respawn', 'wander')),
                   due_at INTEGER NOT NULL, PRIMARY KEY (universe_id, object_id, kind))",
                "PRAGMA user_version = 13",
            ] {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
            db.pool().close().await;
        }
        init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .expect("mudd_init upgrades 13 -> 14");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            db.schema_version().await.unwrap(),
            crate::db::SCHEMA_VERSION
        );
        let table: String = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'deadlines'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(
            table.contains("'reset'") && table.contains("'delete'"),
            "{}",
            table
        );
        let triggers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'
             AND name IN ('reset_on_insert', 'reset_on_update', 'wander_on_insert', 'wander_on_update', 'unequip_on_move')",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(triggers, 5);
    }

    /// Upgrading a cluster member's database to 9 records the members it
    /// knows in cluster_nodes (so their ids are never reused)
    #[tokio::test]
    async fn test_upgrade_records_cluster_members() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("member.db");
        init_database(
            &db_path,
            Some("admin"),
            Some("password123"),
            HashMap::new(),
            None,
        )
        .await
        .unwrap();
        {
            let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
            for sql in [
                "DROP TABLE cluster_nodes",
                "DROP TABLE online_players",
                "DROP TABLE payment_requests",
                "DROP TABLE applied_commands",
                "DROP TABLE combat",
                "DROP TABLE deadlines",
                "PRAGMA user_version = 8",
            ] {
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
            sqlx::query(
                "INSERT OR REPLACE INTO raft_meta (key, value) VALUES ('last_membership', ?)",
            )
            .bind(r#"{"log_id":null,"membership":{"configs":[[3]],"nodes":{"3":{"addr":"c:3"}}}}"#)
            .execute(db.pool())
            .await
            .unwrap();
            db.pool().close().await;
        }
        init_database(&db_path, None, None, HashMap::new(), None)
            .await
            .unwrap();
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT node_id FROM cluster_nodes ORDER BY node_id")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(ids, vec![3]);
    }

    /// The tables of a cluster's nodes cannot change one by one
    #[tokio::test]
    async fn test_cluster_member_is_not_upgraded() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("member.db");
        let admin = (Some("admin"), Some("password123"));
        init_database(&path, admin.0, admin.1, HashMap::new(), None)
            .await
            .unwrap();
        let db = Database::open(path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT OR REPLACE INTO raft_meta (key, value) VALUES ('last_membership', ?)")
            .bind(r#"{"log_id":null,"membership":{"configs":[[1,3]],"nodes":{"1":{"addr":"a:1"},"3":{"addr":"c:3"}}}}"#)
            .execute(db.pool())
            .await
            .unwrap();
        // At this version there is nothing to change
        let again = init_database(&path, None, None, HashMap::new(), None).await;
        assert!(again.is_ok(), "{:?}", again);

        let older = format!("PRAGMA user_version = {}", crate::db::SCHEMA_VERSION - 1);
        sqlx::query(sqlx::AssertSqlSafe(older))
            .execute(db.pool())
            .await
            .unwrap();
        let refused = init_database(&path, None, None, HashMap::new(), None).await;
        let why = refused.unwrap_err().to_string();
        assert!(why.contains("one node first"), "{}", why);
    }

    /// All of a new database is in the file that is put in place, also when
    /// closing it left something in the journal (here: another connection
    /// is still open)
    #[tokio::test]
    async fn test_create_leaves_nothing_in_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.db");
        let mut open = None;
        create(&path, async |_| {
            let options = sqlx::sqlite::SqliteConnectOptions::new();
            let pool = sqlx::SqlitePool::connect_with(options.filename(files::unfinished(&path)));
            let pool = pool.await?;
            sqlx::query("SELECT COUNT(*) FROM accounts")
                .execute(&pool)
                .await?;
            open = Some(pool);
            Ok(())
        })
        .await
        .unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        let mut made = options.connect().await.unwrap();
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&mut made)
            .await
            .unwrap();
        assert_eq!(accounts, 0);
        drop(open);
    }
}
