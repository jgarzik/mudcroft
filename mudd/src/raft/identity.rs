//! Which cluster a node belongs to.
//!
//! A cluster has a random id, kept with its data (`server_settings`) and so
//! the same on every member. Nodes name it to each other in `Hello`, and one
//! of another cluster is refused: an address, the CA and the secret are all
//! the same when a node comes back with another database, or when two halves
//! of a cluster have gone separate ways.

use std::io;

use sqlx::SqlitePool;

use crate::db::run::Statement;

/// The write that gives a cluster without an id one
pub fn first_id() -> Statement {
    with_new_id("INSERT OR IGNORE")
}

/// The write that makes this the start of another cluster
pub(super) fn another_id() -> Statement {
    with_new_id("INSERT OR REPLACE")
}

fn with_new_id(insert: &str) -> Statement {
    let id = uuid::Uuid::new_v4().to_string();
    (
        format!("{insert} INTO server_settings (key, value) VALUES ('cluster_id', ?)"),
        vec![serde_json::json!(id)],
    )
}

/// The id of the cluster whose data this is (None: older than such ids)
pub(crate) async fn read(pool: &SqlitePool) -> io::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM server_settings WHERE key = 'cluster_id'")
        .fetch_optional(pool)
        .await
        .map_err(io::Error::other)
}

/// Why not to talk to a node of this cluster; nothing is said against one
/// that does not name any (new, a tool, or an older version)
pub(super) fn refusal(ours: Option<&str>, theirs: Option<&str>) -> Option<String> {
    match (ours, theirs) {
        (Some(ours), Some(theirs)) if ours != theirs => Some(format!(
            "this is a node of another cluster ({ours}, not {theirs})"
        )),
        _ => None,
    }
}
