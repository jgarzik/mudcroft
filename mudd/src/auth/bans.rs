//! Bans: accounts kept out of one universe, or of the whole server
//!
//! Who may ban whom is decided by the caller (`api/moderation.rs`); this is
//! the `bans` table.

use std::sync::Arc;

use serde::Serialize;
use serde_json::json;
use sqlx::sqlite::SqlitePool;

use crate::db::run::{Statement, reader};
use crate::raft::RaftWriter;

/// Where a ban applies
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BanScope {
    /// The whole server: no login, no API, no universe
    Server,
    /// One universe, by id
    Universe(String),
}

impl BanScope {
    /// The `universe_id` column
    fn universe(&self) -> Option<&str> {
        match self {
            Self::Server => None,
            Self::Universe(id) => Some(id),
        }
    }
}

/// A ban as admins see it
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Ban {
    pub account_id: String,
    pub username: String,
    pub reason: String,
    pub created_at: String,
}

/// The `bans` table
pub struct Bans {
    pool: SqlitePool,
    raft_writer: Arc<RaftWriter>,
}

impl Bans {
    pub fn new(pool: SqlitePool, raft_writer: Arc<RaftWriter>) -> Self {
        Self { pool, raft_writer }
    }

    /// Why `account_id` is banned in exactly this scope, if it is
    pub async fn reason(
        &self,
        scope: &BanScope,
        account_id: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT reason FROM bans WHERE account_id = ? AND universe_id IS ?")
                .bind(account_id)
                .bind(scope.universe())
                .fetch_optional(&mut *reader(&self.pool).await?)
                .await?,
        )
    }

    /// Ban an account, or change the reason. A server ban ends its login in
    /// the same write.
    pub async fn add(
        &self,
        scope: &BanScope,
        account_id: &str,
        reason: &str,
        banned_by: &str,
    ) -> anyhow::Result<()> {
        let mut statements: Vec<Statement> = vec![(
            "INSERT OR REPLACE INTO bans (account_id, universe_id, reason, banned_by, created_at)
             VALUES (?, ?, ?, ?, ?)"
                .to_string(),
            vec![
                json!(account_id),
                json!(scope.universe()),
                json!(reason),
                json!(banned_by),
                json!(crate::clock::rfc3339_now()),
            ],
        )];
        if *scope == BanScope::Server {
            statements.push((
                "UPDATE accounts SET token = NULL WHERE id = ?".to_string(),
                vec![json!(account_id)],
            ));
        }
        self.raft_writer.execute_batch(statements).await
    }

    /// Lift a ban; false if there was none
    pub async fn lift(&self, scope: &BanScope, account_id: &str) -> anyhow::Result<bool> {
        let deleted = self
            .raft_writer
            .execute(
                "DELETE FROM bans WHERE account_id = ? AND universe_id IS ?",
                vec![json!(account_id), json!(scope.universe())],
            )
            .await?;
        Ok(deleted.rows_affected > 0)
    }

    /// Everyone banned in this scope, by name
    pub async fn list(&self, scope: &BanScope) -> anyhow::Result<Vec<Ban>> {
        Ok(sqlx::query_as(
            "SELECT b.account_id, a.username, b.reason, b.created_at
             FROM bans b JOIN accounts a ON a.id = b.account_id
             WHERE b.universe_id IS ? ORDER BY a.username",
        )
        .bind(scope.universe())
        .fetch_all(&mut *reader(&self.pool).await?)
        .await?)
    }
}
