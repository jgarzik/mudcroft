//! Snapshots of the game tables
//!
//! The tables already are the state machine, kept on disk, so taking a
//! snapshot costs nothing but making what was applied durable: it is a
//! position, and lets Raft purge its log. The database is copied only when
//! another node needs it ([`SnapshotSource::copy`]), to a file that is then
//! streamed to it and attached there, so no size of database is ever held
//! in memory.
//!
//! The copy is made when it is sent, so it can be newer than the position
//! Raft asked for. It carries its own position, and everything in it is
//! committed, which is all the receiver relies on.

use std::io;
use std::path::{Path, PathBuf};

use openraft::alias::{LogIdOf, SnapshotMetaOf, StoredMembershipOf};
use sqlx::sqlite::{SqliteConnection, SqlitePool};

use super::storage::{SharedPool, write_meta};
use super::types::TypeConfig;

/// A snapshot's position: the last log entry and membership it includes
pub type SnapshotMeta = SnapshotMetaOf<TypeConfig>;

/// Tables that belong to this node's Raft log store, never to a snapshot
const RAFT_TABLES: [&str; 3] = ["raft_log", "raft_vote", "raft_meta"];

/// What Raft hands around as a snapshot's data
#[derive(Debug)]
pub enum SnapshotData {
    /// This node's own tables, copied when they are sent
    Own(SnapshotSource),
    /// A copy received from the leader
    Received(SnapshotFile),
}

/// A copy of a game database in a private directory (random name, mode
/// 0700), deleted when dropped. Nobody else can create or swap files there,
/// so the fixed file name inside is safe.
#[derive(Debug)]
pub struct SnapshotFile(tempfile::TempDir);

impl SnapshotFile {
    fn new(db_path: Option<&Path>) -> io::Result<Self> {
        let prefix = scratch_prefix(db_path);
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix);
        // Owner only, whatever the umask
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        // Next to the database, which has the room (or can be given it)
        Ok(Self(match db_path.map(directory) {
            Some(dir) => builder.tempdir_in(dir)?,
            None => builder.tempdir()?,
        }))
    }

    /// Where the copy is (or goes)
    pub fn path(&self) -> PathBuf {
        self.0.path().join("snapshot.db")
    }
}

fn directory(db_path: &Path) -> &Path {
    match db_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// How the scratch directories of this database start: no other node's,
/// even if their databases share a directory
fn scratch_prefix(db_path: Option<&Path>) -> String {
    let name = db_path.and_then(Path::file_name).unwrap_or_default();
    format!(".{}-snapshot-", name.to_string_lossy())
}

/// Where snapshots come from and received ones are put: a node's database
#[derive(Debug, Clone)]
pub struct SnapshotSource {
    pool: SharedPool,
    db_path: Option<PathBuf>,
}

impl SnapshotSource {
    /// Snapshots of the database behind `pool`; `db_path` is its file, if it
    /// has one
    pub fn new(pool: SharedPool, db_path: Option<PathBuf>) -> Self {
        Self { pool, db_path }
    }

    /// Delete what a killed process left of copies it was making
    pub fn clean_up(&self) -> io::Result<()> {
        let Some(db_path) = self.db_path.as_deref() else {
            return Ok(());
        };
        let prefix = scratch_prefix(Some(db_path));
        for entry in std::fs::read_dir(directory(db_path))? {
            let entry = entry?;
            let ours = entry.file_name().to_string_lossy().starts_with(&prefix);
            if ours && entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    /// The position applied so far, once everything up to it is durable, so
    /// that the log may be purged through it
    pub async fn durable_position(&self) -> io::Result<SnapshotMeta> {
        let pool = self.pool.read().await;
        let position = read_position(&pool).await?;
        // Applying does not sync. A commit on a connection that does (the
        // pool's default) syncs the whole WAL, earlier commits included.
        let mut conn = pool.acquire().await.map_err(io::Error::other)?;
        write_meta(&mut conn, "durable_fence", &crate::clock::rfc3339_now()).await?;
        Ok(position)
    }

    /// Copy the game tables to a file while writes go on; the copy's own
    /// position and schema version come with it
    pub async fn copy(&self) -> io::Result<(SnapshotMeta, i64, SnapshotFile)> {
        let file = self.receive()?;
        {
            let pool = self.pool.read().await;
            let copy = format!("VACUUM INTO {}", sql_literal(&file.path(), "rwc"));
            sqlx::query(sqlx::AssertSqlSafe(copy))
                .execute(&*pool)
                .await
                .map_err(io::Error::other)?;
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(file.path())
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete);
        let copy = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(io::Error::other)?;
        let position = read_position(&copy).await?;
        let schema_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&copy)
            .await
            .map_err(io::Error::other)?;
        // Only the game tables travel: this node's log and vote stay here
        for table in RAFT_TABLES {
            let drop_table = format!("DROP TABLE IF EXISTS {}", ident(table));
            sqlx::query(sqlx::AssertSqlSafe(drop_table))
                .execute(&copy)
                .await
                .map_err(io::Error::other)?;
        }
        copy.close().await;
        Ok((position, schema_version, file))
    }

    /// A place for a copy, to be written to [`SnapshotFile::path`]
    pub fn receive(&self) -> io::Result<SnapshotFile> {
        SnapshotFile::new(self.db_path.as_deref())
    }

    /// Replace the game tables with a received copy's, in one transaction on
    /// the live database: the node holds the old state or the new, never a
    /// mix, and no connection the application holds is closed
    pub async fn install(&self, meta: &SnapshotMeta, file: &SnapshotFile) -> io::Result<()> {
        // ATTACH cannot run inside a transaction, so it comes first, on a
        // dedicated connection
        let pool = self.pool.read().await;
        let mut conn = pool.acquire().await.map_err(io::Error::other)?;
        let attach = format!(
            "ATTACH DATABASE {} AS snap",
            sql_literal(&file.path(), "ro")
        );
        sqlx::query(sqlx::AssertSqlSafe(attach))
            .execute(&mut *conn)
            .await
            .map_err(io::Error::other)?;
        let replaced = replace_tables(&mut conn, meta).await;
        let detached = sqlx::query("DETACH DATABASE snap")
            .execute(&mut *conn)
            .await
            .map_err(io::Error::other);
        replaced?;
        detached?;
        Ok(())
    }
}

/// The applied position recorded in a database, as of one moment
async fn read_position(pool: &SqlitePool) -> io::Result<SnapshotMeta> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM raft_meta WHERE key IN ('last_applied', 'last_membership')",
    )
    .fetch_all(pool)
    .await
    .map_err(io::Error::other)?;
    let mut last_log_id: Option<LogIdOf<TypeConfig>> = None;
    let mut last_membership = StoredMembershipOf::<TypeConfig>::default();
    for (key, json) in rows {
        if key == "last_applied" {
            last_log_id = serde_json::from_str(&json).map_err(io::Error::other)?;
        } else {
            last_membership = serde_json::from_str(&json).map_err(io::Error::other)?;
        }
    }
    Ok(SnapshotMeta {
        last_log_id,
        last_membership,
    })
}

/// Replace every game table's rows by the attached copy's, and record the
/// copy's position with them
async fn replace_tables(conn: &mut SqliteConnection, meta: &SnapshotMeta) -> io::Result<()> {
    let version: i64 = sqlx::query_scalar("PRAGMA snap.user_version")
        .fetch_one(&mut *conn)
        .await
        .map_err(io::Error::other)?;
    if version != crate::db::SCHEMA_VERSION {
        return Err(io::Error::other(format!(
            "cannot install a snapshot of schema version {} (this node has {})",
            version,
            crate::db::SCHEMA_VERSION
        )));
    }
    let tables = snapshot_tables(conn).await?;
    let mut tx = sqlx::Connection::begin_with(conn, "BEGIN IMMEDIATE")
        .await
        .map_err(io::Error::other)?;
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *tx)
        .await
        .map_err(io::Error::other)?;
    let delete = |t: &String| format!("DELETE FROM main.{}", ident(t));
    let mut statements: Vec<String> = tables.iter().map(delete).collect();
    for table in &tables {
        // (again, for rows that triggers added as others arrived)
        statements.push(delete(table));
        statements.push(copy_rows(&mut tx, table).await?);
    }
    for statement in statements {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut *tx)
            .await
            .map_err(io::Error::other)?;
    }
    write_meta(&mut tx, "last_applied", &meta.last_log_id).await?;
    write_meta(&mut tx, "last_membership", &meta.last_membership).await?;
    tx.commit().await.map_err(io::Error::other)
}

/// The statement that copies a table's rows from the attached snapshot. It
/// names the columns: an upgraded database has them in another order than a
/// new one.
async fn copy_rows(conn: &mut SqliteConnection, table: &str) -> io::Result<String> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'snap') ORDER BY cid")
            .bind(table)
            .fetch_all(conn)
            .await
            .map_err(io::Error::other)?;
    let columns: Vec<String> = columns.iter().map(|c| ident(c)).collect();
    Ok(format!(
        "INSERT INTO main.{t} ({c}) SELECT {c} FROM snap.{t}",
        t = ident(table),
        c = columns.join(", ")
    ))
}

/// Game tables in the attached snapshot, in an order that suits the
/// triggers: credits after their holders (accounts and objects), deadlines
/// after the objects that add them
async fn snapshot_tables(conn: &mut SqliteConnection) -> io::Result<Vec<String>> {
    let mut tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM snap.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         ORDER BY name",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(io::Error::other)?;
    tables.retain(|t| !RAFT_TABLES.contains(&t.as_str()));
    tables.sort_by_key(|t| t == "credits" || t == "deadlines");
    Ok(tables)
}

/// A file URI as a SQLite string literal (ATTACH and VACUUM INTO take no
/// bound file name), with an explicit `mode`: a database opened by URI (the
/// in-memory test pool: `mode=memory`) would otherwise pass its own on. An
/// attached file may not ask for more than the main database was opened
/// with (mudd opens it without create), so reading uses `ro`.
fn sql_literal(path: &Path, mode: &str) -> String {
    let uri = format!(
        "file:{}?mode={}",
        path.to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23"),
        mode
    );
    format!("'{}'", uri.replace('\'', "''"))
}

/// An SQL identifier, quoted
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copies live in a fresh private directory (mode 0700) next to the
    /// database, removed afterwards: nothing in a shared temp dir
    #[test]
    fn test_copies_are_private_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = SnapshotFile::new(Some(&dir.path().join("game.db"))).unwrap();
        let scratch = file.0.path().to_path_buf();
        assert_eq!(scratch.parent(), Some(dir.path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&scratch).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        assert!(!file.path().exists());
        drop(file);
        assert!(!scratch.exists(), "removed when done");
    }

    /// Copies that a killed server left behind go at the next start; those
    /// of another node in the same directory stay
    #[tokio::test]
    async fn test_abandoned_copies_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::test_utils::test_pool().await;
        let source = |name: &str| {
            let shared = std::sync::Arc::new(tokio::sync::RwLock::new(pool.clone()));
            SnapshotSource::new(shared, Some(dir.path().join(name)))
        };
        let ours = source("node1.db").receive().unwrap();
        let theirs = source("node10.db").receive().unwrap();
        source("node1.db").clean_up().unwrap();
        assert!(!ours.0.path().exists());
        assert!(theirs.0.path().exists());
    }

    /// A copy has its source's rows and no others, whatever order the two
    /// databases have their columns in (an upgrade adds them at the end),
    /// and whatever triggers do as rows arrive
    #[tokio::test]
    async fn test_installed_copy_is_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let open = async |name: &str| {
            let path = dir.path().join(name);
            let db = crate::db::Database::new(Some(path.to_str().unwrap()));
            let pool = db.await.unwrap().pool().clone();
            let shared = std::sync::Arc::new(tokio::sync::RwLock::new(pool.clone()));
            (pool, SnapshotSource::new(shared, Some(path)))
        };
        let (from, source) = open("from.db").await;
        let (to, target) = open("to.db").await;
        sqlx::raw_sql(
            "ALTER TABLE timers DROP COLUMN attempts;
             ALTER TABLE timers ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
             INSERT INTO accounts (id, username, password_hash) VALUES ('a', 'a', '');
             INSERT INTO universes (id, name, owner_id) VALUES ('u', 'u', 'a');
             INSERT INTO objects (universe_id, id, class, properties)
                 VALUES ('u', '/o', 'item', '{\"reset_seconds\": 5, \"wander_seconds\": 5}');
             DELETE FROM deadlines;
             INSERT INTO timers (id, universe_id, object_id, method, fire_at, attempts)
                 VALUES ('t', 'u', '/o', 'm', 1, 3);",
        )
        .execute(&from)
        .await
        .unwrap();

        let (meta, _, file) = source.copy().await.unwrap();
        target.install(&meta, &file).await.unwrap();

        let timer = "SELECT attempts, created_at FROM timers";
        let sent: (i64, String) = sqlx::query_as(timer).fetch_one(&from).await.unwrap();
        let got: (i64, String) = sqlx::query_as(timer).fetch_one(&to).await.unwrap();
        assert_eq!(got, sent);
        let deadlines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deadlines")
            .fetch_one(&to)
            .await
            .unwrap();
        assert_eq!(deadlines, 0, "deadlines its source does not have");
    }
}
