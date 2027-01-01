//! Account management service
//!
//! Handles account creation, authentication, and token management.
//!
//! In the server every account write goes through Raft. Offline tools
//! (`mudd_init`, before any Raft node exists) and unit tests write directly.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::sqlite::SqlitePool;
use thiserror::Error;

use crate::raft::RaftWriter;

use super::{generate_token, hash_password, verify_password};

/// Longest password accepted (refused before any hashing)
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Shortest password accepted (the web client asks for the same)
pub const MIN_PASSWORD_CHARS: usize = 6;

/// The rule for a new password
///
/// # Errors
/// The reason it is refused, as a sentence for the user.
pub fn check_new_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!(
            "password must be at least {} characters",
            MIN_PASSWORD_CHARS
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(format!(
            "password must be at most {} bytes",
            MAX_PASSWORD_BYTES
        ));
    }
    Ok(())
}

/// Bounds concurrent argon2 operations: each takes ~19 MiB and a core, so
/// a flood of logins queues here instead of exhausting memory
fn argon2_permits() -> &'static tokio::sync::Semaphore {
    static PERMITS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    PERMITS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        tokio::sync::Semaphore::new(cores)
    })
}

/// The hash an unknown user's login is verified against
fn dummy_hash() -> &'static str {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| hash_password("dummy password").unwrap_or_default())
}

/// Compute the dummy hash now, so even the first login for an unknown user
/// takes no longer than one for a known user (call once at startup)
pub fn prepare_login_timing() {
    let _ = dummy_hash();
}

/// Hash a password off the async executor (argon2 is CPU-heavy)
async fn hash_blocking(password: &str) -> Result<String, AuthError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::Write("password too long".to_string()));
    }
    let permit = argon2_permits()
        .acquire()
        .await
        .map_err(|e| AuthError::Write(e.to_string()))?;
    let password = password.to_string();
    // The permit moves into the blocking task: it is released when hashing
    // ends, even if the request is dropped (and its future with it) sooner
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash_password(&password)
    })
    .await
    .map_err(|e| AuthError::Write(e.to_string()))?
    .map_err(|e| AuthError::Write(format!("password hashing failed: {}", e)))
}

/// Verify a password off the async executor. With no stored hash (unknown
/// user) it still runs a verification against a dummy hash, so the time
/// taken does not reveal whether the account exists.
async fn verify_blocking(password: &str, stored: Option<String>) -> bool {
    if password.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    let Ok(permit) = argon2_permits().acquire().await else {
        return false;
    };
    let password = password.to_string();
    tokio::task::spawn_blocking(move || {
        let _permit = permit; // held until the verify ends (see hash_blocking)
        let found = stored.is_some();
        let hash = stored.unwrap_or_else(|| dummy_hash().to_string());
        verify_password(&password, &hash) && found
    })
    .await
    .unwrap_or(false)
}

/// Account data
#[derive(Debug, Clone)]
pub struct Account {
    pub id: String,
    pub username: String,
    pub access_level: String,
    pub created_at: String,
}

/// Whether new accounts can be registered
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Registration {
    Open,
    Closed,
}

/// Authentication errors
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("username already exists")]
    UsernameExists,

    #[error("invalid credentials")]
    InvalidCredentials,

    /// The password was right, but the account is banned from the server
    #[error("account banned")]
    Banned {
        /// As the admin wrote it; may be empty
        reason: String,
    },

    #[error("account not found")]
    AccountNotFound,

    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("write failed: {0}")]
    Write(String),
}

/// Account service for authentication operations
pub struct AccountService {
    pool: SqlitePool,
    raft_writer: Option<Arc<RaftWriter>>,
}

impl AccountService {
    /// An account service that writes through Raft (the server)
    pub fn new(pool: SqlitePool, raft_writer: Arc<RaftWriter>) -> Self {
        Self {
            pool,
            raft_writer: Some(raft_writer),
        }
    }

    /// An account service that writes directly to SQLite: only for offline
    /// tools that run without a Raft node (`mudd_init`) and tests
    pub fn offline(pool: SqlitePool) -> Self {
        Self {
            pool,
            raft_writer: None,
        }
    }

    /// Run one write, through Raft when available; returns rows affected
    async fn write(&self, sql: &'static str, params: Vec<Value>) -> Result<u64, AuthError> {
        if let Some(ref raft_writer) = self.raft_writer {
            return raft_writer
                .execute(sql, params)
                .await
                .map(|r| r.rows_affected)
                .map_err(|e| AuthError::Write(e.to_string()));
        }
        let mut query = sqlx::query(sql);
        for param in params {
            query = match param {
                Value::Null => query.bind(Option::<String>::None),
                Value::String(v) => query.bind(v),
                other => query.bind(other.to_string()),
            };
        }
        Ok(query.execute(&self.pool).await?.rows_affected())
    }

    /// Create a new account
    pub async fn create_account(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(Account, String), AuthError> {
        // Check if username already exists
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT id FROM accounts WHERE username = ? COLLATE NOCASE")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;

        if existing.is_some() {
            return Err(AuthError::UsernameExists);
        }

        // Generate credentials
        let id = uuid::Uuid::new_v4().to_string();
        let password_hash = hash_blocking(password).await?;
        let token = generate_token();
        let now = crate::clock::rfc3339_now();

        // Insert the account unless a concurrent registration took the name
        // (in any case: "Ann" must not be able to pass for "ann")
        let rows = self
            .write(
                "INSERT INTO accounts (id, username, password_hash, token, access_level, created_at)
                 SELECT ?, ?, ?, ?, 'player', ?
                 WHERE NOT EXISTS
                     (SELECT 1 FROM accounts WHERE username = ? COLLATE NOCASE)",
                vec![
                    json!(id),
                    json!(username),
                    json!(password_hash),
                    json!(token),
                    json!(now),
                    json!(username),
                ],
            )
            .await?;
        if rows == 0 {
            return Err(AuthError::UsernameExists);
        }

        let account = Account {
            id,
            username: username.to_string(),
            access_level: "player".to_string(),
            created_at: now,
        };

        Ok((account, token))
    }

    /// Login with username and password, returns token
    pub async fn login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(Account, String), AuthError> {
        // Get account with password info
        let row: Option<(String, Option<String>, String, String)> = sqlx::query_as(
            "SELECT id, password_hash, access_level, created_at FROM accounts WHERE username = ?",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;

        // Verify even when the account does not exist (constant work)
        let stored_hash = row.as_ref().and_then(|r| r.1.clone());
        if !verify_blocking(password, stored_hash.clone()).await {
            return Err(AuthError::InvalidCredentials);
        }
        let (id, _, access_level, created_at) = row.ok_or(AuthError::InvalidCredentials)?;
        let verified = stored_hash.unwrap_or_default();
        let token = self.start_login(&id, &verified).await?;

        let account = Account {
            id,
            username: username.to_string(),
            access_level,
            created_at,
        };

        Ok((account, token))
    }

    /// Give the account a new token, its password having matched the
    /// `verified` hash
    async fn start_login(&self, id: &str, verified: &str) -> Result<String, AuthError> {
        // The password or a ban may have changed while the hash was
        // compared: the write checks both, so the change wins
        let token = generate_token();
        let rows = self
            .write(
                "UPDATE accounts SET token = ? WHERE id = ? AND password_hash = ? AND NOT EXISTS
                     (SELECT 1 FROM bans WHERE account_id = accounts.id AND universe_id IS NULL)",
                vec![json!(token), json!(id), json!(verified)],
            )
            .await?;
        if rows == 0 {
            let reason: Option<String> = sqlx::query_scalar(
                "SELECT reason FROM bans WHERE account_id = ? AND universe_id IS NULL",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
            return Err(match reason {
                Some(reason) => AuthError::Banned { reason },
                None => AuthError::InvalidCredentials,
            });
        }
        Ok(token)
    }

    /// Change a password, given the current one. Every other login ends;
    /// returns a new token for the caller.
    ///
    /// # Errors
    /// `InvalidCredentials` if `current` is wrong (or was changed meanwhile).
    pub async fn change_password(
        &self,
        account_id: &str,
        current: &str,
        new: &str,
    ) -> Result<String, AuthError> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id = ?")
                .bind(account_id)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        if !verify_blocking(current, stored.clone()).await {
            return Err(AuthError::InvalidCredentials);
        }
        let hash = hash_blocking(new).await?;
        let token = generate_token();
        // Only if the password is still the one verified: a reset that ran
        // meanwhile wins
        let rows = self
            .write(
                "UPDATE accounts SET password_hash = ?, token = ?
                 WHERE id = ? AND password_hash = ?",
                vec![json!(hash), json!(token), json!(account_id), json!(stored)],
            )
            .await?;
        if rows == 0 {
            return Err(AuthError::InvalidCredentials);
        }
        Ok(token)
    }

    /// Set a password without the current one (an admin's reset). Ends the
    /// account's login.
    ///
    /// # Errors
    /// `AccountNotFound` if there is no such account.
    pub async fn reset_password(&self, account_id: &str, new: &str) -> Result<(), AuthError> {
        let hash = hash_blocking(new).await?;
        let rows = self
            .write(
                "UPDATE accounts SET password_hash = ?, token = NULL WHERE id = ?",
                vec![json!(hash), json!(account_id)],
            )
            .await?;
        if rows == 0 {
            return Err(AuthError::AccountNotFound);
        }
        Ok(())
    }

    /// Validate a token and return the associated account
    pub async fn validate_token(&self, token: &str) -> Result<Option<Account>, AuthError> {
        let row: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, username, access_level, created_at FROM accounts WHERE token = ?
             AND NOT EXISTS
                 (SELECT 1 FROM bans WHERE account_id = accounts.id AND universe_id IS NULL)",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(id, username, access_level, created_at)| Account {
            id,
            username,
            access_level,
            created_at,
        }))
    }

    /// Logout by clearing the token
    pub async fn logout(&self, token: &str) -> Result<bool, AuthError> {
        let rows = self
            .write(
                "UPDATE accounts SET token = NULL WHERE token = ?",
                vec![json!(token)],
            )
            .await?;
        Ok(rows > 0)
    }

    /// Get account by ID
    pub async fn get_account(&self, id: &str) -> Result<Option<Account>, AuthError> {
        let row: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, username, access_level, created_at FROM accounts WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(id, username, access_level, created_at)| Account {
            id,
            username,
            access_level,
            created_at,
        }))
    }

    /// Get account by username
    pub async fn get_by_username(&self, username: &str) -> Result<Option<Account>, AuthError> {
        let row: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, username, access_level, created_at FROM accounts WHERE username = ?",
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(id, username, access_level, created_at)| Account {
            id,
            username,
            access_level,
            created_at,
        }))
    }

    /// The account called `name`: exactly, else the only one whose name
    /// differs just in case
    pub async fn find_by_name(&self, name: &str) -> Result<Option<Account>, AuthError> {
        if let Some(account) = self.get_by_username(name).await? {
            return Ok(Some(account));
        }
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT username FROM accounts WHERE username = ? COLLATE NOCASE LIMIT 2",
        )
        .bind(name)
        .fetch_all(&self.pool)
        .await?;
        match names.as_slice() {
            [only] => self.get_by_username(only).await,
            _ => Ok(None),
        }
    }

    /// Create account (simpler alias for create_account, returns just Account)
    pub async fn create(&self, username: &str, password: &str) -> Result<Account, AuthError> {
        let (account, _token) = self.create_account(username, password).await?;
        Ok(account)
    }

    /// Whether anyone may register (`server_settings`; open unless closed)
    pub async fn registration(&self) -> Result<Registration, AuthError> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM server_settings WHERE key = 'registration'")
                .fetch_optional(&self.pool)
                .await?;
        Ok(match value.as_deref() {
            Some("closed") => Registration::Closed,
            _ => Registration::Open,
        })
    }

    /// Open or close registration
    pub async fn set_registration(&self, registration: Registration) -> Result<(), AuthError> {
        let value = match registration {
            Registration::Open => "open",
            Registration::Closed => "closed",
        };
        self.write(
            "INSERT OR REPLACE INTO server_settings (key, value) VALUES ('registration', ?)",
            vec![json!(value)],
        )
        .await?;
        Ok(())
    }

    /// Set an account's global access level
    pub async fn set_access_level(&self, account_id: &str, level: &str) -> Result<(), AuthError> {
        let rows = self
            .write(
                "UPDATE accounts SET access_level = ? WHERE id = ?",
                vec![json!(level), json!(account_id)],
            )
            .await?;

        if rows == 0 {
            return Err(AuthError::AccountNotFound);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_utils::test_pool;

    #[tokio::test]
    async fn test_account_create() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        let (account, token) = service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        assert_eq!(account.username, "testuser");
        assert_eq!(account.access_level, "player");
        assert!(!token.is_empty());

        // The password is stored as an argon2id PHC string, never in clear
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id = ?")
            .bind(&account.id)
            .fetch_one(&service.pool)
            .await
            .unwrap();
        assert!(stored.starts_with("$argon2id$"), "{}", stored);
        assert!(!stored.contains("password123"));
    }

    #[tokio::test]
    async fn test_account_create_duplicate() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        let result = service.create_account("testuser", "different").await;
        assert!(matches!(result, Err(AuthError::UsernameExists)));

        // A name that differs only in case would pass for someone else
        let result = service.create_account("TestUser", "different").await;
        assert!(matches!(result, Err(AuthError::UsernameExists)));
    }

    #[tokio::test]
    async fn test_change_password() {
        let service = AccountService::offline(test_pool().await);
        let (ann, old_token) = service.create_account("ann", "first-pass").await.unwrap();

        let wrong = service
            .change_password(&ann.id, "guess", "second-pass")
            .await;
        assert!(matches!(wrong, Err(AuthError::InvalidCredentials)));
        assert!(service.validate_token(&old_token).await.unwrap().is_some());

        let token = service
            .change_password(&ann.id, "first-pass", "second-pass")
            .await
            .unwrap();
        assert!(service.validate_token(&old_token).await.unwrap().is_none());
        assert!(service.validate_token(&token).await.unwrap().is_some());
        assert!(service.login("ann", "first-pass").await.is_err());
        assert!(service.login("ann", "second-pass").await.is_ok());
    }

    #[tokio::test]
    async fn test_reset_password() {
        let service = AccountService::offline(test_pool().await);
        let (ann, token) = service.create_account("ann", "first-pass").await.unwrap();

        service.reset_password(&ann.id, "given-pass").await.unwrap();
        assert!(service.validate_token(&token).await.unwrap().is_none());
        assert!(service.login("ann", "first-pass").await.is_err());
        assert!(service.login("ann", "given-pass").await.is_ok());

        let nobody = service.reset_password("no-such-id", "given-pass").await;
        assert!(matches!(nobody, Err(AuthError::AccountNotFound)));
    }

    /// A login still hashing the old password when it changes must not end
    /// up logged in
    #[tokio::test]
    async fn test_login_loses_to_a_password_change() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool.clone());
        let id = service.create("slow", "old-password").await.unwrap().id;
        let verified: String = sqlx::query_scalar("SELECT password_hash FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        let token = service
            .change_password(&id, "old-password", "new-password")
            .await
            .unwrap();

        let late = service.start_login(&id, &verified).await;
        assert!(matches!(late, Err(AuthError::InvalidCredentials)));
        let holder = service.validate_token(&token).await.unwrap();
        assert!(holder.is_some(), "the owner's new login was replaced");
    }

    #[tokio::test]
    async fn test_registration_setting() {
        let service = AccountService::offline(test_pool().await);
        assert_eq!(service.registration().await.unwrap(), Registration::Open);
        for setting in [Registration::Closed, Registration::Open] {
            service.set_registration(setting).await.unwrap();
            assert_eq!(service.registration().await.unwrap(), setting);
        }
    }

    #[test]
    fn test_check_new_password() {
        assert!(check_new_password("12345").is_err());
        assert!(check_new_password("123456").is_ok());
        assert!(check_new_password(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
    }

    #[tokio::test]
    async fn test_login_success() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        let (account, token) = service.login("testuser", "password123").await.unwrap();

        assert_eq!(account.username, "testuser");
        assert!(!token.is_empty());
    }

    #[tokio::test]
    async fn test_login_wrong_password() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        let result = service.login("testuser", "wrongpassword").await;
        assert!(matches!(result, Err(AuthError::InvalidCredentials)));
    }

    /// Overlong passwords are refused before any hashing
    #[tokio::test]
    async fn test_overlong_password_refused() {
        let service = AccountService::offline(test_pool().await);
        let huge = "x".repeat(MAX_PASSWORD_BYTES + 1);
        assert!(service.create_account("longpw", &huge).await.is_err());
        service
            .create_account("longpw", "password123")
            .await
            .unwrap();
        assert!(matches!(
            service.login("longpw", &huge).await,
            Err(AuthError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn test_login_nonexistent_user() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        let result = service.login("nouser", "password").await;
        assert!(matches!(result, Err(AuthError::InvalidCredentials)));
    }

    #[tokio::test]
    async fn test_validate_token() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        let (_, token) = service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        let account = service.validate_token(&token).await.unwrap();
        assert!(account.is_some());
        assert_eq!(account.unwrap().username, "testuser");
    }

    #[tokio::test]
    async fn test_validate_invalid_token() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        let account = service.validate_token("invalidtoken").await.unwrap();
        assert!(account.is_none());
    }

    #[tokio::test]
    async fn test_logout() {
        let pool = test_pool().await;
        let service = AccountService::offline(pool);

        let (_, token) = service
            .create_account("testuser", "password123")
            .await
            .unwrap();

        // Token should be valid
        assert!(service.validate_token(&token).await.unwrap().is_some());

        // Logout
        let logged_out = service.logout(&token).await.unwrap();
        assert!(logged_out);

        // Token should be invalid now
        assert!(service.validate_token(&token).await.unwrap().is_none());
    }
}
